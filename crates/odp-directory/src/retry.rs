use crate::{ExchangeError, HttpResponse, TransportError};
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// Bounds automatic retries of read-only operations. The default permits three
/// retries and a cumulative 30 seconds of scheduled waits per operation.
#[derive(Clone, Copy, Debug)]
pub struct ReadRetryPolicy {
    enabled: bool,
    wait: Duration,
    deadline: Option<Instant>,
}

impl Default for ReadRetryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            wait: Duration::from_secs(30),
            deadline: None,
        }
    }
}

impl ReadRetryPolicy {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
    /// Shorten the cumulative delay allowance. Zero-delay retries remain eligible.
    pub fn with_max_wait(mut self, wait: Duration) -> Self {
        self.wait = self.wait.min(wait);
        self
    }
    /// Absolute deadline for dispatches, including the initial attempt.
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }
}

#[derive(Default, Debug)]
struct Spent {
    retries: u8,
    wait: Duration,
}

/// Internal operation state shared by the Directory and Agent crates.
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct ReadBudget {
    policy: ReadRetryPolicy,
    spent: Option<Arc<Mutex<Spent>>>,
}

impl ReadBudget {
    pub fn new(policy: ReadRetryPolicy) -> Self {
        Self {
            policy,
            spent: None,
        }
    }
    pub fn scoped(&self) -> Self {
        let mut scoped = self.clone();
        scoped.spent.get_or_insert_with(Default::default);
        scoped
    }
    pub fn branch(&self, client: &Self) -> Self {
        let mut branch = self.clone();
        branch.policy.enabled &= client.policy.enabled;
        branch.policy.wait = branch.policy.wait.min(client.policy.wait);
        branch.policy.deadline = branch
            .policy
            .deadline
            .into_iter()
            .chain(client.policy.deadline)
            .min();
        branch
    }
    fn reserve(&self, response: &Result<HttpResponse, ExchangeError>) -> Option<Duration> {
        let (status, headers) = match response {
            Ok(r) => (r.status, &r.headers),
            Err(
                ExchangeError::BodyRead {
                    status, headers, ..
                }
                | ExchangeError::TooLarge {
                    status, headers, ..
                },
            ) => (*status, headers),
            Err(ExchangeError::Transport(_)) => return None,
        };
        if !self.policy.enabled || !matches!(status, 429 | 503) {
            return None;
        }
        let mut spent = self.spent.as_ref()?.lock().ok()?;
        if spent.retries >= 3 {
            return None;
        }
        let delay = match headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
        {
            Some((_, value)) => parse_delay(value.trim())?,
            None if status == 503 => {
                let base = 250u64 << spent.retries;
                Duration::from_millis(base + getrandom::u64().ok()? % base)
            }
            None => return None,
        };
        if delay > self.policy.wait.saturating_sub(spent.wait)
            || self.policy.deadline.is_some_and(|d| {
                tokio::time::Instant::from_std(d)
                    .saturating_duration_since(tokio::time::Instant::now())
                    <= delay
            })
        {
            return None;
        }
        spent.retries += 1;
        spent.wait += delay;
        Some(delay)
    }

    pub async fn send<F: Future<Output = Result<HttpResponse, ExchangeError>>>(
        &self,
        mut dispatch: impl FnMut() -> F,
    ) -> Result<HttpResponse, ExchangeError> {
        let expired = || {
            ExchangeError::Transport(TransportError {
                message: "ODP read deadline elapsed".into(),
            })
        };
        let mut previous = None;
        loop {
            let response = if let Some(deadline) = self.policy.deadline {
                let end = tokio::time::Instant::from_std(deadline);
                if end <= tokio::time::Instant::now() {
                    return previous.unwrap_or_else(|| Err(expired()));
                }
                match tokio::time::timeout_at(end, dispatch()).await {
                    Ok(response) => response,
                    Err(_) => return previous.unwrap_or_else(|| Err(expired())),
                }
            } else {
                dispatch().await
            };
            let Some(delay) = self.reserve(&response) else {
                return response;
            };
            previous = Some(response);
            if delay.is_zero() {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(delay).await;
            }
        }
    }
}

fn parse_delay(value: &str) -> Option<Duration> {
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok().map(Duration::from_secs);
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    async fn attempts(policy: ReadRetryPolicy, status: u16, header: Option<&str>) -> usize {
        let calls = Cell::new(0);
        let response = ReadBudget::new(policy)
            .scoped()
            .send(|| {
                calls.set(calls.get() + 1);
                std::future::ready(Ok(HttpResponse {
                    status,
                    body: vec![],
                    headers: header
                        .map(|v| ("Retry-After".into(), v.into()))
                        .into_iter()
                        .collect(),
                }))
            })
            .await
            .unwrap();
        assert_eq!(response.status, status);
        calls.get()
    }
    #[tokio::test(start_paused = true)]
    async fn only_retries_eligible_responses_inside_the_budget() {
        let policy = ReadRetryPolicy::default();
        for status in [401, 402, 403, 410, 422, 500, 502, 504] {
            assert_eq!(attempts(policy, status, Some("0")).await, 1);
        }
        for status in [429, 503] {
            for delay in ["60", "31", "-2", "bad", "+1", "18446744073709551616"] {
                assert_eq!(attempts(policy, status, Some(delay)).await, 1);
            }
            assert_eq!(attempts(policy, status, Some("0")).await, 4);
            assert_eq!(
                attempts(policy, status, Some("Wed, 21 Oct 2015 07:28:00 GMT")).await,
                4
            );
            assert_eq!(
                attempts(ReadRetryPolicy::disabled(), status, Some("0")).await,
                1
            );
            assert_eq!(
                attempts(
                    policy.with_max_wait(Duration::from_secs(1)),
                    status,
                    Some("2")
                )
                .await,
                1
            );
            let start = tokio::time::Instant::now();
            assert_eq!(
                attempts(
                    policy.with_deadline((start + Duration::from_secs(1)).into_std()),
                    status,
                    Some("2")
                )
                .await,
                1
            );
            assert_eq!(tokio::time::Instant::now(), start);
            assert_eq!(attempts(policy, status, Some("30")).await, 2);
            assert_eq!(start.elapsed(), Duration::from_secs(30));
            assert_eq!(attempts(policy, status, Some("10")).await, 4);
        }
        assert_eq!(attempts(policy, 429, None).await, 1);
        let start = tokio::time::Instant::now();
        assert_eq!(attempts(policy, 503, None).await, 4);
        assert!((1750..=3500).contains(&start.elapsed().as_millis()));
    }
    #[tokio::test(start_paused = true)]
    async fn cancelling_a_wait_does_not_dispatch_again() {
        let calls = Cell::new(0);
        let budget = ReadBudget::default().scoped();
        let read = budget.send(|| {
            calls.set(calls.get() + 1);
            std::future::ready(Ok(HttpResponse {
                status: 429,
                body: vec![],
                headers: [("retry-after".into(), "5".into())].into(),
            }))
        });
        assert!(
            tokio::time::timeout(Duration::from_secs(1), read)
                .await
                .is_err()
        );
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(calls.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_limits_the_initial_read_and_preserves_known_status_on_retry_timeout() {
        for retry in [false, true] {
            let start = tokio::time::Instant::now();
            let policy = ReadRetryPolicy::default()
                .with_deadline((start + Duration::from_secs(2)).into_std());
            let calls = Cell::new(0);
            let result = ReadBudget::new(policy)
                .scoped()
                .send(|| async {
                    calls.set(calls.get() + 1);
                    if retry && calls.get() == 1 {
                        return Ok(HttpResponse {
                            status: 503,
                            headers: [("retry-after".into(), "0".into())].into(),
                            body: vec![],
                        });
                    }
                    std::future::pending().await
                })
                .await;
            assert_eq!(start.elapsed(), Duration::from_secs(2));
            if retry {
                assert_eq!(calls.get(), 2);
                assert_eq!(result.unwrap().status, 503);
            } else {
                assert_eq!(calls.get(), 1);
                assert!(matches!(result, Err(ExchangeError::Transport(_))));
            }
        }
    }
}

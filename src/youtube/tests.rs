pub(crate) mod api;
pub(crate) mod loopback;
pub(crate) mod playlist;
use super::*;
use std::collections::VecDeque;

const GOOD: &str = r#"{"items":[{"number":7}],"nextPageToken":"next"}"#;
const PRIVATE: &str = "https://fixture.invalid/private?key=SECRET&q=RAW&signature=SIGNED";

#[derive(Deserialize)]
struct Item {
    number: u32,
}

type Step = (Duration, Result<Response>);

fn reply(code: u16, body: &str, delay: Option<&str>) -> Step {
    let mut response = http::Response::builder().status(code);
    if let Some(value) = delay {
        response = response.header(RETRY_AFTER, value);
    }
    (
        Duration::ZERO,
        Ok(response.body(body.to_owned()).unwrap().into()),
    )
}

fn status(code: u16) -> Step {
    reply(code, GOOD, None)
}

fn after(ms: u64, step: Step) -> Step {
    (Duration::from_millis(ms), step.1)
}

struct Script {
    steps: Mutex<VecDeque<Step>>,
    calls: AtomicUsize,
}

impl Transport for Script {
    async fn send(&self, _: &Url) -> Result<Response> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let (delay, result) = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("extra request");
        if !delay.is_zero() {
            time::sleep(delay).await;
        }
        result
    }

    fn backoff(&self) -> Duration {
        Duration::from_millis(150)
    }
}

fn script(steps: impl IntoIterator<Item = Step>) -> Client<Script> {
    Client::with_transport(Script {
        steps: Mutex::new(steps.into_iter().collect()),
        calls: AtomicUsize::new(0),
    })
}

impl Client<Script> {
    fn calls(&self) -> usize {
        self.transport.calls.load(Ordering::Relaxed)
    }

    async fn read(&self, kind: Kind) -> Result<u32> {
        self.run(kind, async |op| read(op).await).await
    }
}

impl<T> Client<T> {
    pub(crate) fn assert_idle(&self) {
        assert_eq!(self.active.available_permits(), ACTIVE);
        assert_eq!(self.outstanding.available_permits(), OUTSTANDING);
    }
}

async fn read(op: &Operation<'_, Script>) -> Result<u32> {
    let page = op.page::<Item>(&PRIVATE.parse().unwrap()).await?;
    assert_eq!(page.next_page_token.as_deref(), Some("next"));
    Ok(page.items[0].number)
}

#[tokio::test(start_paused = true)]
async fn rejects_malformed_or_denied_responses_without_echoing_provider_data() {
    for (status, body, expected) in [
        (200, PRIVATE, Error::Malformed),
        (200, r#"[[{"number":7}],"next",null]"#, Error::Malformed),
        (200, r#"{"items":null}"#, Error::Malformed),
        (200, r#"{"items":[{"number":"SECRET"}]}"#, Error::Malformed),
        (
            200,
            r#"{"items":[],"error":{"message":"SECRET"}}"#,
            Error::Malformed,
        ),
        (401, PRIVATE, Error::Denied),
        (403, "{}", Error::Denied),
        (
            403,
            r#"{"error":{"errors":[{"reason":"forbidden"}]}}"#,
            Error::Denied,
        ),
        (
            403,
            r#"{"error":{"errors":[{"reason":"rateLimitExceeded"}]}}"#,
            Error::Throttled,
        ),
        (
            403,
            r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#,
            Error::Throttled,
        ),
        (
            403,
            r#"{"error":{"message":"SECRET","errors":[{"reason":"other"},{"reason":"quotaExceeded"}]}}"#,
            Error::Quota,
        ),
        (
            429,
            r#"{"error":{"errors":[{"reason":"dailyLimitExceeded"}]}}"#,
            Error::Quota,
        ),
        (429, "bad json", Error::Throttled),
        (400, PRIVATE, Error::Rejected),
        (501, PRIVATE, Error::Rejected),
    ] {
        let client = script([reply(status, body, None)]);
        let error = client.read(Kind::Lookup).await.unwrap_err();
        assert_eq!(error, expected);
        assert_redacted(error);
        assert_eq!(client.calls(), 1);
        client.assert_idle();
    }
}

fn assert_redacted(error: Error) {
    let text = format!("{error} {error:?}");
    for private in [
        "SECRET",
        "RAW",
        "SIGNED",
        "private",
        "http",
        "127.0.0.1",
        "fixture",
        "number",
    ] {
        assert!(!text.contains(private));
    }
    assert!(std::error::Error::source(&error).is_none());
}

#[tokio::test(start_paused = true)]
async fn only_reads_can_retry_once_and_search_never_retries() {
    for step in [status(503), (Duration::ZERO, Err(Error::ReadTimeout))] {
        let client = script([step]);
        assert!(client.read(Kind::Search).await.is_err());
        assert_eq!(client.calls(), 1);
        client.assert_idle();
    }
    for code in [500, 502, 503, 504] {
        let client = script([status(code), status(code)]);
        let start = Instant::now();
        assert_eq!(client.read(Kind::Lookup).await, Err(Error::Server));
        assert_eq!(client.calls(), 2);
        assert_eq!(start.elapsed(), Duration::from_millis(150));
        client.assert_idle();
    }
    let client = script([(Duration::ZERO, Err(Error::ReadTimeout)), status(200)]);
    assert_eq!(client.read(Kind::Lookup).await, Ok(7));
    assert_eq!(client.calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn throttle_waits_apply_across_commands_and_cannot_extend_a_deadline() {
    let client = script([
        reply(429, "{}", Some("2")),
        status(200),
        reply(503, "", Some("3")),
        status(200),
        reply(429, "", Some("86400")),
    ]);
    let start = Instant::now();
    assert_eq!(client.read(Kind::Search).await, Err(Error::Throttled));
    assert_eq!(client.calls(), 1);
    assert_eq!(client.read(Kind::Lookup).await, Ok(7));
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    assert_eq!(client.read(Kind::Lookup).await, Ok(7));
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    assert_eq!(client.read(Kind::Lookup).await, Err(Error::Throttled));
    assert_eq!(client.read(Kind::Lookup).await, Err(Error::Throttled));
    assert_eq!(client.calls(), 5);
    client.assert_idle();
    let date = "Thu, 01 Jan 2099 00:00:00 GMT".parse().unwrap();
    assert!(error::retry_after(&date) > REFRESH);
    for bad in ["nonsense", "9999999999999999999999"] {
        assert_eq!(
            error::retry_after(&bad.parse().unwrap()),
            Duration::from_secs(1)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn refresh_shares_the_retry_and_page_limits_across_both_lists() {
    let client = script([status(503), status(503)]);
    let result = client.refresh(read, read).await;
    assert_eq!(result, Err(Error::Server));
    assert_eq!(client.calls(), 2);
    client.assert_idle();

    let client = script([status(502), status(200), status(500)]);
    let result = client
        .run(Kind::Refresh, async |op| {
            read(op).await?;
            read(op).await
        })
        .await;
    assert_eq!(result, Err(Error::Server));
    assert_eq!(client.calls(), 3);

    let client = script((0..MAX_PAGES).map(|_| status(200)));
    let result = client
        .refresh(
            async |op| {
                for _ in 0..MAX_PAGES / 2 {
                    read(op).await?;
                }
                Ok(())
            },
            async |op| {
                for _ in 0..=MAX_PAGES / 2 {
                    read(op).await?;
                }
                Ok(())
            },
        )
        .await;
    assert_eq!(result, Err(Error::PageLimit));
    assert_eq!(client.calls(), MAX_PAGES);
    client.assert_idle();
}

#[tokio::test(start_paused = true)]
async fn deadlines_cover_all_pages_backoff_retry_and_sibling_reads() {
    for (second, count) in [(4900, 2), (4800, 2), (4700, 3)] {
        let client = script([
            after(50, status(200)),
            after(second, status(503)),
            after(500, status(200)),
        ]);
        let start = Instant::now();
        let result = client
            .run(Kind::Lookup, async |op| {
                read(op).await?;
                read(op).await
            })
            .await;
        assert_eq!(result, Err(Error::Deadline));
        assert_eq!(client.calls(), count);
        assert_eq!(start.elapsed(), INTERACTIVE);
        client.assert_idle();
    }
    let client = script([
        after(60000, status(200)),
        after(91000, status(200)),
        after(60000, status(200)),
    ]);
    let start = Instant::now();
    let result = client
        .refresh(
            async |op| {
                read(op).await?;
                read(op).await
            },
            read,
        )
        .await;
    assert_eq!(result, Err(Error::Deadline));
    assert_eq!(start.elapsed(), REFRESH);
    assert_eq!(client.calls(), 3);
    client.assert_idle();
}

async fn pending(future: impl Future) {
    tokio::select! {
        biased;
        _ = future => panic!("expected pending work"),
        _ = std::future::ready(()) => {}
    }
}

#[tokio::test(start_paused = true)]
async fn admission_is_bounded_cancellable_and_charged_to_the_operation() {
    let client = script([
        after(60000, status(200)),
        after(60000, status(200)),
        status(200),
    ]);
    let mut stalled = Vec::new();
    for _ in 0..OUTSTANDING {
        let mut work = Box::pin(client.read(Kind::Refresh));
        pending(&mut work).await;
        stalled.push(work);
    }
    assert_eq!(client.calls(), ACTIVE);
    assert_eq!(client.read(Kind::Lookup).await, Err(Error::Busy));
    drop(stalled.pop());
    let start = Instant::now();
    assert_eq!(client.read(Kind::Lookup).await, Err(Error::Deadline));
    assert_eq!(start.elapsed(), INTERACTIVE);
    assert_eq!(client.calls(), ACTIVE);
    drop(stalled);
    client.assert_idle();
    assert_eq!(client.read(Kind::Lookup).await, Ok(7));
    assert_eq!(client.calls(), ACTIVE + 1);
}

#[tokio::test(start_paused = true)]
async fn cancellation_in_backoff_does_not_retain_a_slot_or_issue_a_retry() {
    let client = script([status(503)]);
    let mut work = Box::pin(client.read(Kind::Lookup));
    pending(&mut work).await;
    assert_eq!(client.active.available_permits(), ACTIVE);
    drop(work);
    time::advance(INTERACTIVE).await;
    assert_eq!(client.calls(), 1);
    client.assert_idle();
}

#[tokio::test(start_paused = true)]
async fn a_late_admission_does_not_reset_the_clock() {
    let client = script([after(500, status(200))]);
    let slots = client.active.acquire_many(ACTIVE as u32).await.unwrap();
    let start = Instant::now();
    let release = async {
        time::sleep(Duration::from_millis(4800)).await;
        drop(slots);
    };
    let (result, ()) = tokio::join!(client.read(Kind::Lookup), release);
    assert_eq!(result, Err(Error::Deadline));
    assert_eq!(start.elapsed(), INTERACTIVE);
    assert_eq!(client.calls(), 1);
    client.assert_idle();
}

#[tokio::test(start_paused = true)]
async fn a_search_and_its_followup_share_the_two_page_cap_and_never_retry() {
    for (code, expected) in [(200, Error::PageLimit), (503, Error::Server)] {
        let client = script([status(200), status(code)]);
        let result = client
            .run(Kind::Search, async |op| {
                read(op).await?;
                read(op).await?;
                read(op).await
            })
            .await;
        assert_eq!(result, Err(expected));
        assert_eq!(client.calls(), 2);
        client.assert_idle();
    }
}

use super::{
    loopback::{Fixture, body, closed},
    *,
};
use crate::{
    media::{Library, VideoId},
    youtube::{api::duration, budget::Budget},
};
use serde_json::json;
use std::{
    fs,
    path::Path,
    sync::{Arc, atomic::Ordering::Relaxed},
};

pub(crate) const EMPTY: &str = r#"{"items":[]}"#;
pub(crate) const ONE: &str = r#"{"items":[{"id":{"videoId":"abcdefghijk"}}]}"#;
const QUOTA: &str = r#"{"error":{"errors":[{"reason":"quotaExceeded"}]}}"#;
const DAY: &str = "2026-12-31T07:59:59Z";

pub(crate) fn video(id: &str, title: &str) -> serde_json::Value {
    json!({"id":id, "snippet":{"title":title, "channelTitle":"Station"},
        "status":{"privacyStatus":"public","uploadStatus":"processed"},
        "contentDetails":{"duration":"PT0.04S"}})
}

pub(crate) fn detail(id: &str) -> String {
    json!({"items":[video(id,"Generated tone")]}).to_string()
}

fn budget(dir: &Path) -> Budget {
    Budget::new(dir.join("quota"), || Ok(DAY.parse().unwrap()))
}

impl DataApi {
    pub(crate) fn transport_client(&self) -> &Client {
        &self.client
    }
    pub(crate) fn offline(fixture: &Fixture, dir: &Path, used: u8) -> Result<Arc<Self>> {
        let allowance = budget(dir);
        allowance.initialize(used)?;
        Ok(Arc::new(Self::new(
            Client::new()?,
            fixture.url.clone(),
            allowance,
        )))
    }
}

impl<T> DataApi<T> {
    pub(crate) fn assert_counts(
        &self,
        searches: usize,
        details: usize,
        hits: usize,
        blocked: usize,
    ) {
        let c = &self.counts;
        assert_eq!(
            (
                c.searches.load(Relaxed),
                c.details.load(Relaxed),
                c.hits.load(Relaxed),
                c.blocked.load(Relaxed)
            ),
            (searches, details, hits, blocked)
        );
        self.client.assert_idle();
    }
}

fn scripted(budget: Budget, steps: impl IntoIterator<Item = Step>) -> DataApi<Script> {
    DataApi::new(script(steps), PRIVATE.parse().unwrap(), budget)
}

fn ok(body: &str) -> Step {
    reply(200, body, None)
}

#[test]
fn iso_video_duration_is_checked_and_uses_fixed_length_days() {
    for (text, millis) in [
        ("P2D", 172800000),
        ("P1DT2H3M4S", 93784000),
        ("PT11H", 39600000),
        ("PT7M1S", 421000),
        ("PT0.04S", 40),
    ] {
        assert_eq!(duration(text), Some(Duration::from_millis(millis)));
    }
    for bad in [
        "",
        "P0D",
        "PT0S",
        "P",
        "PT",
        "P3DT",
        "P3Y",
        "P1M",
        "P1W",
        "PT-1S",
        "P2H",
        "PT2S1M",
        "PT4M2M",
        "PT99999999999999999999999999S",
        "P18446744073709551615D",
        "2h30m",
    ] {
        assert_eq!(duration(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn omissions_are_unavailable_and_failures_never_expose_data() {
    let id: VideoId = "abcdefghijk".parse().unwrap();
    let mut hidden = video("abcdefghijk", "SECRET");
    hidden["status"]["privacyStatus"] = json!("private");
    let mut failed = video("abcdefghijk", "SECRET");
    failed["status"]["uploadStatus"] = json!("failed");
    let good = video("abcdefghijk", "OK");
    for (response, error) in [
        (EMPTY.to_owned(), Error::Unavailable),
        (detail("Abcdefghijk"), Error::Unavailable),
        (json!({"items":[hidden]}).to_string(), Error::Unavailable),
        (json!({"items":[failed]}).to_string(), Error::Unavailable),
        (json!({"items":[good,good]}).to_string(), Error::Malformed),
        (detail(PRIVATE), Error::Malformed),
        (
            r#"{"items":[{"id":"abcdefghijk","title":"SECRET"}]}"#.into(),
            Error::Malformed,
        ),
        (PRIVATE.into(), Error::Malformed),
    ] {
        let api = scripted(budget(Path::new("unused")), [ok(&response)]);
        assert_eq!(api.lookup(&id).await.unwrap_err(), error);
        assert_redacted(error);
        api.assert_counts(0, 1, 0, 0);
    }
    for unknown in [json!(null), json!("invalid"), json!("P0D")] {
        let mut row = good.clone();
        row["contentDetails"]["duration"] = unknown;
        let api = scripted(
            budget(Path::new("unused")),
            [status(503), ok(&json!({"items":[row]}).to_string())],
        );
        assert_eq!(api.lookup(&id).await.unwrap().duration, None);
        api.assert_counts(0, 2, 0, 0);
    }
}

#[tokio::test]
async fn search_charges_empty_and_failed_dispatches_only_and_never_retries() {
    let tmp = tempfile::tempdir().unwrap();
    let budget = budget(tmp.path());
    budget.initialize(0).unwrap();
    let api = scripted(
        budget,
        [
            ok(EMPTY),
            status(503),
            reply(403, PRIVATE, None),
            reply(429, PRIVATE, Some("0")),
            ok(ONE),
            status(503),
            ok(&json!({"items":vec![json!({"id":{"videoId":"abcdefghijk"}});11]}).to_string()),
            ok(r#"{"items":[{"id":{"videoId":"bad"}}]}"#),
            ok(ONE),
            ok(EMPTY),
        ],
    );
    assert!(api.suggestions("Empty").await.unwrap().tracks.is_empty());
    assert!(api.suggestions("Empty").await.unwrap().tracks.is_empty());
    for expected in [
        Error::Server,
        Error::Denied,
        Error::Throttled,
        Error::Server,
        Error::Malformed,
        Error::Malformed,
    ] {
        let error = api.suggestions("empty").await.err().unwrap();
        assert_eq!(error, expected);
        assert_redacted(error);
    }
    assert!(api.suggestions("empty").await.unwrap().tracks.is_empty());
    api.assert_counts(8, 2, 1, 0);
    assert_eq!(
        fs::read_to_string(tmp.path().join("quota")).unwrap(),
        "2026-12-31 008\n"
    );
}

#[tokio::test(start_paused = true)]
async fn both_pages_share_five_seconds_including_cooldown() {
    let tmp = tempfile::tempdir().unwrap();
    let budget = budget(tmp.path());
    budget.initialize(0).unwrap();
    let api = scripted(
        budget,
        [
            after(1500, ok(ONE)),
            after(1600, ok(&detail("abcdefghijk"))),
        ],
    );
    api.client.cool_down(Duration::from_secs(2));
    let start = Instant::now();
    assert_eq!(api.suggestions("slow").await.err(), Some(Error::Deadline));
    assert_eq!(start.elapsed(), INTERACTIVE);
    api.assert_counts(1, 1, 0, 0);
}

#[tokio::test]
async fn encoded_one_page_and_one_batch_restore_search_order_and_keep_original_expiry()
-> crate::Result<()> {
    let fixture = Fixture::new().await;
    let tmp = tempfile::tempdir()?;
    let api = DataApi::offline(&fixture, tmp.path(), 0)?;
    let mut lib: Library = serde_json::from_value(json!({"directory":tmp.path(),"youtube":true}))?;
    lib.inject_offline(api.clone());
    const QUERY: &str = "Music & café+/|=?#";
    let first = "Abcdefghijk";
    let second = "abcdefghijk";
    let ids = [first, first, "missing0000", second, "private0000"];
    let results =
        json!({"nextPageToken":"IGNORE","items":ids.map(|id|json!({"id":{"videoId":id}}))});
    let mut hidden = video("private0000", "SECRET");
    hidden["status"]["privacyStatus"] = json!("private");
    let mut song = video(first, "Station - Interview");
    song["contentDetails"]["duration"] = json!("P1DT1S");
    let details = json!({"items":[hidden,video(second,"Music Official Audio"), song]});
    let server = async {
        let (mut socket, path) = fixture.accept_path().await;
        assert_eq!(
            path,
            "/youtube/v3/search?part=snippet&type=video&order=relevance&maxResults=10&q=Music+%26+caf%C3%A9%2B%2F%7C%3D%3F%23&fields=items%28id%2FvideoId%29"
        );
        body(&mut socket, &results.to_string(), false).await;
        let path = fixture.request(&mut socket).await;
        assert_eq!(
            path,
            "/youtube/v3/videos?part=snippet%2CcontentDetails%2Cstatus&id=Abcdefghijk%2Cmissing0000%2Cabcdefghijk%2Cprivate0000&fields=items%28id%2Csnippet%28title%2CchannelTitle%29%2CcontentDetails%2Fduration%2Cstatus%28privacyStatus%2CuploadStatus%29%29"
        );
        body(&mut socket, &details.to_string(), true).await;
    };
    let (tracks, ()) = time::timeout(INTERACTIVE, async {
        tokio::join!(lib.search(QUERY), server)
    })
    .await?;
    let tracks = tracks?;
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].title, "Station - Interview");
    assert_eq!(tracks[0].artist, "Station");
    assert_eq!(tracks[0].duration, Some(Duration::from_secs(86401)));
    assert_eq!(tracks[1].title, "Music Official Audio");
    let link = "https://youtu.be/Abcdefghijk";
    time::pause();
    time::advance(Duration::from_secs(299)).await;
    assert_eq!(lib.search(QUERY).await?[0].source, tracks[0].source);
    lib.youtube = false;
    assert!(lib.video(link).await.is_err() && lib.search(QUERY).await.is_err());
    lib.youtube = true;
    assert!(lib.playlist("PLfixture123").await.is_err());
    time::advance(Duration::from_secs(3300)).await;
    assert_eq!(lib.video(link).await?.source, tracks[0].source);
    assert_eq!(lib.video(second).await?.source, tracks[1].source);
    api.assert_counts(1, 1, 1, 0);
    time::advance(Duration::from_secs(1)).await;
    time::resume();
    let server = async {
        let (mut socket, path) = fixture.accept_path().await;
        assert!(path.contains("&id=Abcdefghijk&"));
        body(&mut socket, &detail(first), true).await;
    };
    let (track, ()) =
        time::timeout(INTERACTIVE, async { tokio::join!(lib.video(link), server) }).await?;
    assert_eq!(track?.title, "Generated tone");
    api.assert_counts(1, 2, 1, 0);
    assert_eq!(fixture.calls(), 3);
    Ok(())
}

#[tokio::test]
async fn two_listeners_race_for_slot_100_then_restart_and_cross_pacific_midnight()
-> crate::Result<()> {
    for (before, after, reset) in [
        (DAY, "2026-12-31T08:00:00Z", "2026-12-31"),
        ("2026-07-01T06:59:59Z", "2026-07-01T07:00:00Z", "2026-07-01"),
        ("2026-03-09T06:59:59Z", "2026-03-09T07:00:00Z", "2026-03-09"),
        ("2026-11-02T07:59:59Z", "2026-11-02T08:00:00Z", "2026-11-02"),
    ] {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("quota");
        let now = Arc::new(Mutex::new(before.parse()?));
        let open = || {
            let now = now.clone();
            Budget::new(path.clone(), move || Ok(*now.lock().unwrap()))
        };
        open().initialize(99)?;
        let api = scripted(open(), [ok(EMPTY)]);
        let (a, b) = tokio::join!(api.suggestions("left"), api.suggestions("right"));
        let (winner, loser) = if a.is_ok() { ("left", b) } else { ("right", a) };
        assert_eq!(loser.err(), Some(Error::SearchExhausted));
        assert!(api.suggestions(winner).await?.tracks.is_empty());
        api.assert_counts(1, 0, 1, 1);
        assert_eq!(fs::read_to_string(&path)?, format!("{reset} 100\n"));
        drop(api);
        let api = scripted(open(), [ok(&detail("abcdefghijk")), ok(EMPTY)]);
        let err = api.suggestions("101").await.err().unwrap();
        assert_eq!(
            err.to_string(),
            "YouTube search is out of requests for today. Paste a YouTube link or try `.find`."
        );
        api.lookup(&"abcdefghijk".parse()?).await?;
        api.assert_counts(0, 1, 0, 1);
        *now.lock().unwrap() = after.parse()?;
        assert!(api.suggestions("101").await?.tracks.is_empty());
        api.assert_counts(1, 1, 0, 1);
        assert_eq!(
            fs::read_to_string(&path)?,
            format!("{} 001\n", open().reset()?)
        );
    }
    Ok(())
}

#[tokio::test]
async fn provider_exhaustion_seals_only_the_search_bucket_across_restart() -> crate::Result<()> {
    let tmp = tempfile::tempdir()?;
    budget(tmp.path()).initialize(0)?;
    let api = scripted(
        budget(tmp.path()),
        [
            ok(EMPTY),
            reply(403, QUOTA, Some("900")),
            ok(&detail("abcdefghijk")),
        ],
    );
    api.suggestions("cached").await?;
    for _ in 0..2 {
        assert_eq!(
            api.suggestions("other").await.err(),
            Some(Error::SearchExhausted)
        );
    }
    api.suggestions("cached").await?;
    api.lookup(&"abcdefghijk".parse()?).await?;
    api.assert_counts(2, 1, 1, 1);
    drop(api);
    let api = scripted(budget(tmp.path()), [ok(&detail("abcdefghijk"))]);
    assert_eq!(
        api.suggestions("restart").await.err(),
        Some(Error::SearchExhausted)
    );
    api.lookup(&"abcdefghijk".parse()?).await?;
    api.assert_counts(0, 1, 0, 1);
    Ok(())
}

#[tokio::test]
async fn lost_corrupt_unwritable_and_bad_clock_state_deny_only_search() -> crate::Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("quota");
    let api = scripted(budget(tmp.path()), [ok(&detail("abcdefghijk"))]);
    assert_eq!(
        api.suggestions("missing").await.err(),
        Some(Error::Accounting)
    );
    for corrupt in [
        "",
        "SECRET",
        "2026-12-31 101\n",
        "2026-12-31 01",
        "2027-01-01 000\n",
        "2026-12-31 001\nextra",
    ] {
        fs::write(&path, corrupt)?;
        assert_eq!(
            api.suggestions("blocked").await.err(),
            Some(Error::Accounting)
        );
        assert_eq!(fs::read_to_string(&path)?, corrupt);
    }
    api.lookup(&"abcdefghijk".parse()?).await?;
    api.assert_counts(0, 1, 0, 7);
    fs::write(&path, "2026-12-31 001\n")?;
    let api = scripted(Budget::new(path.clone(), || Err(Error::Accounting)), []);
    assert_eq!(
        api.suggestions("clock").await.err(),
        Some(Error::Accounting)
    );
    api.assert_counts(0, 0, 0, 1);
    #[cfg(unix)]
    {
        // /proc/self/fd contains a readable file but cannot host its replacement.
        use std::os::fd::AsRawFd;
        let file = fs::File::open(&path)?;
        let alias = format!("/proc/self/fd/{}", file.as_raw_fd());
        let api = scripted(Budget::new(alias.into(), || Ok(DAY.parse().unwrap())), []);
        assert_eq!(
            api.suggestions("unwritable").await.err(),
            Some(Error::Accounting)
        );
        api.assert_counts(0, 0, 0, 1);
        assert_eq!(fs::read_to_string(&path)?, "2026-12-31 001\n");
    }
    Ok(())
}

#[tokio::test]
async fn cancellation_refunds_only_before_dispatch_and_releases_duplicate_guard()
-> crate::Result<()> {
    let tmp = tempfile::tempdir()?;
    let fixture = Fixture::new().await;
    let api = DataApi::offline(&fixture, tmp.path(), 99)?;
    let path = tmp.path().join("quota");
    // Exercise the drop during the short disk reservation window.
    let allowance = budget(tmp.path());
    drop(allowance.reserve().await?);
    let slot = allowance.reserve().await?;
    drop(slot);
    // Synchronize with the asynchronous rollback before using a new instance.
    time::timeout(Duration::from_secs(2), async {
        while fs::read_to_string(&path).unwrap() != "2026-12-31 099\n" {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let active = api.client.active.acquire_many(ACTIVE as u32).await?;
    let mut miss = Box::pin(api.suggestions("same"));
    pending(&mut miss).await;
    assert_eq!(api.suggestions("same").await.err(), Some(Error::Busy));
    drop(miss);
    drop(active);
    api.assert_counts(0, 0, 0, 1);
    let mut miss = Box::pin(api.suggestions("same"));
    let socket = time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            socket = fixture.stall() => socket,
            _ = &mut miss => panic!("early search completion"),
        }
    })
    .await?;
    drop(miss);
    closed(socket).await;
    assert_eq!(
        api.suggestions("same").await.err(),
        Some(Error::SearchExhausted)
    );
    api.assert_counts(1, 0, 0, 2);
    assert_eq!(fixture.calls(), 1);
    assert_eq!(fs::read_to_string(&path)?, "2026-12-31 100\n");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn query_keys_are_exact_and_hits_do_not_extend_expiry_or_change_fifo_order()
-> crate::Result<()> {
    let tmp = tempfile::tempdir()?;
    let budget = budget(tmp.path());
    budget.initialize(0)?;
    let api = scripted(budget, (0..36).map(|_| ok(EMPTY)));
    api.suggestions("A").await?;
    api.suggestions("a").await?;
    time::advance(Duration::from_secs(299)).await;
    api.suggestions("A").await?;
    time::advance(Duration::from_secs(1)).await;
    api.suggestions("A").await?;
    for i in 0..31 {
        api.suggestions(&i.to_string()).await?;
    }
    api.suggestions("A").await?;
    api.suggestions("new").await?;
    api.suggestions("A").await?;
    api.assert_counts(36, 0, 2, 0);
    Ok(())
}

#[tokio::test]
async fn detail_quota_stops_wasted_searches_without_spending_the_remaining_tally()
-> crate::Result<()> {
    let tmp = tempfile::tempdir()?;
    let now = Arc::new(Mutex::new(DAY.parse()?));
    let clock = now.clone();
    let allowance = Budget::new(tmp.path().join("quota"), move || Ok(*clock.lock().unwrap()));
    allowance.initialize(0)?;
    let api = scripted(
        allowance,
        [
            ok(EMPTY),
            ok(ONE),
            reply(403, QUOTA, None),
            ok(ONE),
            ok(&detail("abcdefghijk")),
        ],
    );
    api.suggestions("cached").await?;
    assert_eq!(api.suggestions("new").await.err(), Some(Error::Quota));
    assert_eq!(api.suggestions("new").await.err(), Some(Error::Quota));
    assert_eq!(
        api.lookup(&"abcdefghijk".parse()?).await.unwrap_err(),
        Error::Quota
    );
    api.suggestions("cached").await?;
    api.assert_counts(2, 1, 1, 1);
    assert_eq!(
        fs::read_to_string(tmp.path().join("quota"))?,
        "2026-12-31 002\n"
    );
    *now.lock().unwrap() = "2026-12-31T08:00:00Z".parse()?;
    api.suggestions("new").await?;
    api.assert_counts(3, 2, 1, 1);
    Ok(())
}

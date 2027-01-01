use super::{
    api::video,
    loopback::{Fixture, body},
    *,
};
use crate::{media::PlaylistId, youtube::budget::Budget};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, atomic::AtomicI64},
};

pub(crate) const MUSIC: &str = "PLmusic12345";
pub(crate) const ADS: &str = "PLcommercials";
pub(crate) const DATE: i64 = 1_800_000_000;

pub(crate) fn injected(f: &Fixture, dir: &Path, now: &Arc<AtomicI64>) -> Arc<DataApi> {
    let now = now.clone();
    let budget = Budget::new(dir.join("quota"), move || {
        jiff::Timestamp::from_second(now.load(Ordering::Relaxed)).map_err(|_| Error::Accounting)
    });
    Arc::new(DataApi::new(Client::new().unwrap(), f.url.clone(), budget))
}

pub(crate) fn page(source: &str, start: usize, ids: &[&str], total: usize) -> Value {
    let items: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            json!({
                "id":format!("{source}-{}",start+i),
                "snippet":{"playlistId":source,"position":start+i},
                "contentDetails":{"videoId":id},
                "status":{"privacyStatus":"public"}
            })
        })
        .collect();
    let mut page = json!({"pageInfo":{"totalResults":total}, "items":items});
    if start + ids.len() < total {
        page["nextPageToken"] = json!(format!("next+&/={}", start + ids.len()));
    }
    page
}

pub(crate) fn confirm(source: &str, count: usize) -> Value {
    json!({"pageInfo":{"totalResults":1}, "items":[{"id":source,
        "contentDetails":{"itemCount":count}, "status":{"privacyStatus":"public"}}]})
}

fn success(data: &Value) -> Step {
    reply(200, &data.to_string(), None)
}

async fn run(steps: Vec<Step>, calls: usize) -> Result<Vec<crate::radio::Track>> {
    let api = DataApi::new(
        script(steps),
        PRIVATE.parse().unwrap(),
        Budget::new("unused".into(), || Ok(jiff::Timestamp::UNIX_EPOCH)),
    );
    let source = PlaylistId::try_from(MUSIC.to_owned()).unwrap();
    let answer = api.playlists(Some(&source), None, DATE).await;
    api.client.assert_idle();
    assert_eq!(api.client.calls(), calls);
    if let Err(err) = answer {
        assert_redacted(err);
    }
    answer.map(|(songs, spots)| {
        assert!(spots.is_empty());
        songs
    })
}

#[tokio::test]
async fn rejects_incomplete_conflicting_and_positional_sequences_before_details() {
    let first = page(MUSIC, 0, &["abcdefghijk"], 2);
    let last = page(MUSIC, 1, &["abcdefghijk"], 2);
    for (field, value) in [
        ("/items/0/id", json!("PLmusic12345-0")),
        ("/items/0/id", json!(" ")),
        ("/items/0/snippet/position", json!(2)),
        ("/items/0/snippet/playlistId", json!(ADS)),
        ("/items/0/contentDetails/videoId", json!(PRIVATE)),
        ("/items/0/contentDetails", json!(["abcdefghijk"])),
        ("/pageInfo/totalResults", json!(3)),
        ("/pageInfo", json!([2])),
        ("/items", json!([])),
        ("/items", json!([null])),
    ] {
        let mut bad = last.clone();
        *bad.pointer_mut(field).unwrap() = value;
        assert_eq!(
            run(vec![success(&first), success(&bad)], 2)
                .await
                .unwrap_err(),
            Error::Malformed
        );
    }
    for token in [json!(""), json!(null), json!(false)] {
        let mut bad = first.clone();
        bad["nextPageToken"] = token;
        assert!(run(vec![success(&bad)], 1).await.is_err());
    }
    let mut early = first.clone();
    early.as_object_mut().unwrap().remove("nextPageToken");
    let mut cycle = page(MUSIC, 1, &["abcdefghijk"], 3);
    cycle["nextPageToken"] = first["nextPageToken"].clone();
    for bad in [
        early,
        json!({"items":[]}),
        json!({"pageInfo":{"totalResults":0}}),
        page(MUSIC, 0, &["abcdefghijk"; 51], 51),
    ] {
        assert!(run(vec![success(&bad)], 1).await.is_err());
    }
    assert!(
        run(
            vec![
                success(&page(MUSIC, 0, &["abcdefghijk"], 3)),
                success(&cycle)
            ],
            2
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn requires_exact_public_empty_confirmation_and_nonempty_usable_tracks() {
    let empty = page(MUSIC, 0, &[], 0);
    let mut private = confirm(MUSIC, 0);
    private["items"][0]["status"]["privacyStatus"] = json!("private");
    for bad in [
        confirm(ADS, 0),
        confirm(MUSIC, 1),
        json!({"items":[]}),
        private,
        json!({"items":[{"id":MUSIC}]}),
        json!({"pageInfo":{"totalResults":1},"items":[]}),
    ] {
        assert!(run(vec![success(&empty), success(&bad)], 2).await.is_err());
    }
    assert!(
        run(vec![success(&empty), success(&confirm(MUSIC, 0))], 2)
            .await
            .unwrap()
            .is_empty()
    );
    let mut all_private = page(MUSIC, 0, &["abcdefghijk"], 1);
    all_private["items"][0]["status"]["privacyStatus"] = json!("private");
    assert_eq!(
        run(vec![success(&all_private)], 1).await.unwrap_err(),
        Error::NoUsableRows
    );
    let one = page(MUSIC, 0, &["abcdefghijk"], 1);
    assert_eq!(
        run(vec![success(&one), success(&json!({"items":[]}))], 2)
            .await
            .unwrap_err(),
        Error::NoUsableRows
    );
    assert_eq!(
        run(vec![reply(403, PRIVATE, None)], 1).await.unwrap_err(),
        Error::Denied
    );
}

#[tokio::test(start_paused = true)]
async fn details_and_confirmation_share_retry_deadline_and_page_limit() {
    let one = page(MUSIC, 0, &["abcdefghijk"], 1);
    assert_eq!(
        run(vec![status(503), success(&one), status(503)], 3)
            .await
            .unwrap_err(),
        Error::Server
    );
    let start = Instant::now();
    assert_eq!(
        run(
            vec![
                after(89000, success(&page(MUSIC, 0, &[], 0))),
                after(1500, success(&confirm(MUSIC, 0)))
            ],
            2
        )
        .await
        .unwrap_err(),
        Error::Deadline
    );
    assert_eq!(start.elapsed(), REFRESH);
    let pages = (0..64)
        .map(|i| success(&page(MUSIC, i, &["abcdefghijk"], 64)))
        .collect();
    assert_eq!(run(pages, 64).await.unwrap_err(), Error::PageLimit);
}

#[tokio::test]
async fn raw_positions_and_encoded_token_precede_case_sensitive_join_and_repetitions()
-> crate::Result<()> {
    let fixture = Fixture::new().await;
    let tmp = tempfile::tempdir()?;
    let api = DataApi::offline(&fixture, tmp.path(), 0)?;
    let source = PlaylistId::try_from(MUSIC.to_owned())?;
    let a = "Abcdefghijk";
    let b = "abcdefghijk";
    let mut first = page(MUSIC, 0, &[a, "private0000"], 6);
    first["items"][1]["status"]["privacyStatus"] = json!("private");
    let last = page(MUSIC, 2, &["missing0000", b, a, "deleted0000"], 6);
    let mut deleted = video("deleted0000", "SECRET");
    deleted["status"]["uploadStatus"] = json!("deleted");
    let server = async {
        let (mut s, path) = fixture.accept_path().await;
        assert!(path.starts_with("/youtube/v3/playlistItems?part=snippet%2CcontentDetails%2Cstatus&playlistId=PLmusic12345&maxResults=50&fields="));
        assert!(path.contains("pageInfo%2FtotalResults"));
        assert!(!path.contains("SECRET"));
        body(&mut s, &first.to_string(), false).await;
        assert_eq!(
            fixture.request(&mut s).await,
            format!("{path}&pageToken=next%2B%26%2F%3D2")
        );
        body(&mut s, &last.to_string(), false).await;
        let details = fixture.request(&mut s).await;
        assert!(details.contains("&id=Abcdefghijk%2Cmissing0000%2Cabcdefghijk%2Cdeleted0000&"));
        body(
            &mut s,
            &json!({"items":[video(b,"same"),deleted,video(a,"same")]}).to_string(),
            true,
        )
        .await;
    };
    let (result, ()) = time::timeout(Duration::from_secs(3), async {
        tokio::join!(api.playlists(Some(&source), None, DATE), server)
    })
    .await?;
    let tracks = result?.0;
    assert_eq!(
        tracks.iter().map(|t| t.link().unwrap()).collect::<Vec<_>>(),
        [a, b, a].map(|id| format!("https://www.youtube.com/watch?v={id}"))
    );
    api.assert_counts(0, 1, 0, 0);
    Ok(())
}

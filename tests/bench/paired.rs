// Compiled in bot::worker::tests::http only by the disposable release driver.
// Both sides use the same binary. The real CLI sees only generated info files.
use super::*;
use crate::{
    media::CachePolicy,
    stream::{fixture, loopback},
    youtube::tests::{
        loopback::payload,
        playlist::{ADS, MUSIC},
    },
};
use serde_json::json;
use std::{fs, time::Instant};

fn records(port: u16, n: usize) -> Result<()> {
    let video = |id: &str, title: &str| {
        json!({"id": id, "title": title, "channel":"Station", "duration":0.04,
            "url":format!("http://127.0.0.1:{port}/audio/{id}"),
            "ext":"wav","extractor":"generic","extractor_key":"Generic"})
    };
    for (source, range) in [(MUSIC, 0..1000), (ADS, 1000..1050)] {
        let mut entries = Vec::new();
        for i in range {
            let id = format!("{i:011}");
            let mut record = video(&id, &format!("Song {id}"));
            if i <= n {
                fs::write(format!("{id}.json"), record.to_string())?;
            }
            record["_type"] = json!("url");
            entries.push(record);
        }
        let list = json!({"_type":"playlist","id":source,"title":"Fixture",
            "extractor":"generic","extractor_key":"Generic",
            "playlist_count":entries.len(),"entries":entries});
        fs::write(format!("{source}.json"), list.to_string())?;
    }
    for id in (0..n)
        .map(|i| format!("c{i:010}"))
        .chain(["abcdefghijk".into()])
    {
        fs::write(
            format!("{id}.json"),
            video(&id, "Generated tone").to_string(),
        )?;
    }
    Ok(())
}

fn local() -> Result<()> {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut file = hound::WavWriter::create("tone.wav", spec)?;
    for _ in 0..2 {
        for pair in loopback::samples(500).as_chunks::<2>().0 {
            file.write_sample(i16::from_le_bytes(*pair))?;
        }
    }
    file.finalize()?;
    Ok(())
}

// Drop the server as well if a client fails before issuing its GET.
async fn timed<T, U>(
    client: impl Future<Output = Result<T>>,
    server: impl Future<Output = U>,
) -> Result<(T, U)> {
    time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(client, async { Ok(server.await) })
    })
    .await?
}

fn sample(phase: &str, metric: &str, elapsed: Duration) {
    println!("SAMPLE {phase} {metric} {}", elapsed.as_nanos());
}

async fn catalog(p: &mut Player, f: &Fixture, rust: bool, n: usize) -> Result<()> {
    fs::write("phase", "refresh")?;
    for _ in 0..n {
        let server = async {
            if rust {
                playlist::serve(f, 1000, Some(50), 0).await;
            }
        };
        let start = Instant::now();
        let (loaded, ()) = timed(p.station.load(CachePolicy::Fetch), server).await?;
        let (songs, spots) = loaded;
        sample("refresh", "fetch", start.elapsed());
        assert_eq!((songs.len(), spots.len()), (1000, 50));
        for (i, t) in songs.iter().chain(&spots).enumerate() {
            assert_eq!(t.source, Source::Youtube(format!("{i:011}").parse()?));
            assert_eq!(t.api_fetched.is_some(), rust);
        }
        p.radio.replace_library(songs);
        p.radio.set_commercials(spots);
        let start = Instant::now();
        let (songs, spots) = p.station.load(CachePolicy::PreferCache).await?;
        sample("refresh", "saved", start.elapsed());
        assert_eq!((songs.len(), spots.len()), (1000, 50));
    }
    assert_eq!(f.calls(), if rust { n * 42 } else { 0 });
    println!("COUNT refresh {} {}", f.calls(), payload());
    Ok(())
}

async fn searches(p: &Player, f: &Fixture, rust: bool, n: usize) -> Result<()> {
    let before = (f.calls(), payload());
    for i in 0..n {
        let query = format!("sample {i}");
        for phase in ["search", "repeat"] {
            fs::write("phase", phase)?;
            let server = async {
                if rust && phase == "search" {
                    let (mut socket, path) = f.accept_path().await;
                    assert!(path.starts_with("/youtube/v3/search?"));
                    body(&mut socket, ONE, false).await;
                    assert!(f.request(&mut socket).await.contains("&id=abcdefghijk&"));
                    body(&mut socket, &detail("abcdefghijk"), true).await;
                }
            };
            let start = Instant::now();
            let (tracks, ()) = timed(p.station.library.search(&query), server).await?;
            sample(phase, "lookup", start.elapsed());
            assert_eq!(tracks.len(), 1);
            assert_eq!(tracks[0].source, Source::Youtube("abcdefghijk".parse()?));
        }
    }
    println!(
        "COUNT search {} {}",
        f.calls() - before.0,
        payload() - before.1
    );
    Ok(())
}

async fn starts(p: &mut Player, f: &Fixture, audio: &Fixture, rust: bool, n: usize) -> Result<()> {
    p.radio.continuous = true;
    p.radio.set_rate(0);
    for phase in ["cold", "warm", "rotation", "local"] {
        fs::write("phase", phase)?;
        let before = (f.calls(), payload(), audio.calls());
        let mut last = None;
        let rotation = phase == "rotation";
        let file = phase == "local";
        for i in 0..n + usize::from(rotation) {
            let id = if phase == "cold" {
                format!("c{i:010}")
            } else {
                format!("{i:011}")
            };
            let hz = if file {
                500
            } else {
                500 + 50 * i + usize::from(phase == "cold") * 6000
            };
            fixture::expect(&loopback::samples(hz));
            let req = request("play", &format!("https://youtu.be/{id}"));
            let start = Instant::now();
            let selection = if file {
                Selection::Request(Track {
                    source: Source::File("tone.wav".into()),
                    ..song("Local")
                })
            } else if rotation {
                p.radio.advance(false).unwrap()
            } else {
                let server = async {
                    if rust && phase == "cold" {
                        let (mut socket, path) = f.accept_path().await;
                        assert!(path.contains(&format!("&id={id}&")));
                        body(&mut socket, &detail(&id), true).await;
                    }
                };
                let (track, ()) = timed(p.prepare_start(&req), server).await?;
                Selection::Request(track.unwrap())
            };
            let track = p.radio.begin(selection);
            let ready = Instant::now();
            if !file {
                assert_eq!(track.source, Source::Youtube(id.parse()?));
                assert_eq!(track.api_fetched.is_some(), rust);
                assert_eq!(track.duration, Some(Duration::from_millis(40)));
            }
            let server = async {
                if file {
                    return None;
                }
                let mut socket = loopback::accept(audio, &id).await;
                let get = Instant::now();
                loopback::header(&mut socket, &id, loopback::length(2)).await;
                loopback::tone(&mut socket, hz, 2, 2, 3840).await.unwrap();
                Some(get)
            };
            let (times, get) = timed(fixture::measure(&track), server).await?;
            let [open, pcm, sent, end] = times;
            p.radio.finish(Duration::from_millis(40));
            if !rotation || i > 0 {
                if !file && !rotation {
                    sample(phase, "metadata", ready - start);
                }
                if let Some(get) = get {
                    sample(phase, "to_get", get - ready);
                    sample(phase, "from_get", sent - get);
                }
                for (name, at) in [("open", open), ("pcm", pcm), ("sent", sent)] {
                    sample(phase, name, at - start);
                }
                sample(phase, "audio", sent - ready);
                if let Some(prev) = last {
                    sample(phase, "gap", sent - prev);
                }
            }
            last = rotation.then_some(end);
        }
        let calls = audio.calls() - before.2;
        assert_eq!(calls, if file { 0 } else { n + usize::from(rotation) });
        let metadata = f.calls() - before.0;
        assert_eq!(metadata, if phase == "cold" && rust { n } else { 0 });
        println!("COUNT {phase} {metadata} {}", payload() - before.1);
        println!(
            "COUNT {phase}_audio {calls} {}",
            calls as u64 * loopback::length(2)
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore]
async fn paired_station() -> Result<()> {
    let n = std::env::var("SAMPLES")?.parse::<usize>()?;
    assert!((1..=100).contains(&n));
    let cwd = std::env::current_dir()?;
    assert_eq!(cwd, std::fs::canonicalize(std::env::var("TMPDIR")?)?);
    assert!(cwd.join("yt-dlp").is_file() && !cwd.join(".yt-dlp").exists());
    assert!(!cwd.join("radio.json").exists());
    let rust = match std::env::var("AUDIO")?.as_str() {
        "cli" => false,
        "rust" => true,
        _ => return Err("unknown fixture".into()),
    };
    let (mut p, _tx) = player()?;
    let f = Fixture::new().await;
    let audio = Fixture::new().await;
    let port = audio.url.port().unwrap();
    let api = DataApi::offline(&f, std::path::Path::new("."), 0)?;
    if rust {
        playlist::configure(&mut p, &api);
        fixture::generated(port, n, 2)?;
    } else {
        p.station.library.youtube = true;
        p.station.library.playlist = Some(MUSIC.to_owned().try_into()?);
        p.station.library.commercials = Some(ADS.to_owned().try_into()?);
    }
    local()?;
    records(port, n)?;
    let limit = Duration::from_secs(n as u64 * 12 + 10);
    time::timeout(limit, catalog(&mut p, &f, rust, n)).await??;
    time::timeout(limit, starts(&mut p, &f, &audio, rust, n)).await??;
    time::timeout(limit, searches(&p, &f, rust, n)).await??;
    if rust {
        api.assert_counts(n, n * 23, n, 0);
    }
    Ok(())
}

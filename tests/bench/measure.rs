// Included in bot::worker::tests, with its offline Discord context.
#[tokio::test]
#[ignore]
async fn station_benchmark() -> Result<()> {
    use crate::{media::CachePolicy, stream::fixture};
    use std::{fs, path::Path, time::Instant};

    let count = std::env::var("SAMPLES")?.parse::<usize>()?;
    let (mut station, tx) = player()?;
    station.station.library.youtube = true;
    station.station.library.playlist = Some("PLfixture123".into());
    let (songs, spots) = station.station.load(CachePolicy::Fetch).await?;
    assert_eq!(songs.len(), 1000);
    station.radio.add(songs);
    station.radio.set_commercials(spots);
    station.radio.continuous = true;

    // An actual outstanding HTTP read, with only the local dispatch timed.
    let driver = async {
        while !Path::new("blocked").exists() {
            time::sleep(Duration::from_millis(1)).await;
        }
        for _ in 0..count {
            let input = Input::Command(request("loop", ""));
            let start = Instant::now();
            tx.send(input).await.unwrap();
            loop {
                if let Some(end) = fixture::CONTROL.take() {
                    println!("SAMPLE control dispatch {}", (end - start).as_nanos());
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        fs::write("release", []).unwrap();
    };
    let stall = station.load_media("Stalled", async |s| {
        s.library.playlist("PLstalled123").await
    });
    let (result, _) = time::timeout(Duration::from_secs(8), async {
        tokio::join!(stall, driver)
    })
    .await?;
    result?;
    station.radio.looping = false;

    fixture::exercise_controls(&station.radio.songs[0]).await?;
    for kind in ["cold", "warm", "rotation", "local", "cli"] {
        if std::env::var("ROTATION_ONLY").as_deref() == Ok("1") && kind != "rotation" {
            continue;
        }
        fs::write("phase", kind)?;
        let mut previous = None;
        if kind == "rotation" {
            let track = station.radio.advance(false).unwrap().track();
            previous = Some(fixture::measure(&track).await?[3]);
        }
        for i in 0..count {
            let id = match kind {
                "cold" => format!("c{i:010}"),
                "cli" => "real0000000".to_owned(),
                _ => format!("{:011}", i % 1000),
            };
            let req = request("play", &format!("https://youtu.be/{id}"));
            let empty = (kind == "cli").then(|| player().unwrap());
            let start = Instant::now();
            let sample = async {
                let track = match kind {
                    "local" => Track {
                        source: Source::File("tone.wav".into()),
                        ..song("Local")
                    },
                    "rotation" => station.radio.advance(false).unwrap().track(),
                    "cli" => {
                        let (mut empty, _tx) = empty.unwrap();
                        empty.station.library.youtube = true;
                        empty.prepare_start(&req).await?.unwrap()
                    }
                    _ => station.prepare_start(&req).await?.unwrap(),
                };
                let ready = Instant::now();
                if !matches!(kind, "local" | "rotation") {
                    assert_eq!(
                        track.link().unwrap(),
                        format!("https://www.youtube.com/watch?v={id}")
                    );
                }
                let mut row = vec![];
                if !matches!(kind, "local" | "rotation") {
                    row.push(("metadata", ready - start));
                }
                if kind != "cli" {
                    let [open, pcm, sent, last] = fixture::measure(&track).await?;
                    row.extend([
                        ("open", open - start),
                        ("pcm", pcm - start),
                        ("sent", sent - start),
                        ("audio", sent - ready),
                    ]);
                    if let Some(prev) = previous {
                        row.push(("gap", sent - prev));
                        previous = Some(last);
                    }
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(row)
            };
            match time::timeout(Duration::from_secs(5), sample).await {
                Ok(Ok(row)) => {
                    for (name, value) in row {
                        println!("SAMPLE {kind} {name} {}", value.as_nanos());
                    }
                }
                Ok(Err(_)) => println!("FAILED {kind} failure"),
                Err(_) => println!("FAILED {kind} timeout"),
            }
        }
    }
    Ok(())
}

//! Queue views borrow just the visible requests. The worker may have consumed
//! or cleared the queue since the buttons on a message were rendered.
use super::{
    EXPIRED, HISTORY, MessageId, PAGE_SIZE, Page, Player, Result, header, pagination, song_row,
};
use discordrs::request::{CreateMessage, EditMessage, EmbedFooter};

impl Player {
    fn queue_page(&self, page: usize) -> Page {
        let queue = &self.radio.queue;
        let total = queue.len();
        let pages = total.div_ceil(PAGE_SIZE).max(1);
        let page = page.min(pages - 1);
        let start = page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(total);
        let (mut embed, mut text) = header(self.list_playing(), None, "Queued requests");
        if queue.is_empty() {
            text.push_str("The queue is empty.");
        }
        for (offset, track) in queue.range(start..end).enumerate() {
            song_row(&mut text, start + offset, track, None, None);
        }
        embed.description = Some(text.trim_end().into());
        let range = match total {
            0 | 1 => format!("{total} queued"),
            _ if pages == 1 => format!("{total} queued  •  Oldest first"),
            _ if end == start + 1 => format!("Request {end} of {total}  •  Oldest first"),
            _ => format!("{}–{end} of {total} queued  •  Oldest first", start + 1),
        };
        embed.footer = Some(EmbedFooter::new(format!("{range}  •  The Bone Zone Radio")));
        let mut rows = Vec::new();
        if pages > 1 {
            rows.push(pagination("requests", page, pages));
        }
        Page { embed, rows }
    }

    pub(in crate::bot) fn queue_message(&self) -> CreateMessage {
        self.queue_page(0).message()
    }

    pub(crate) async fn post_queue(&mut self) -> Result<()> {
        let id = if self.station.library.uses_api() {
            self.offline_message(self.queue_message())?
        } else {
            self.ctx
                .http
                .create_message(self.station.channel, &self.queue_message())
                .await?
                .id
        };
        // A read-only view needs only its message ID. Keep these separate so
        // browsing the queue never expires a rotation or search dropdown.
        if self.radio.queue.len() > PAGE_SIZE {
            self.queue_views.push_front(id);
            self.queue_views.truncate(HISTORY);
        }
        Ok(())
    }

    pub(super) fn queue_edit(&self, id: MessageId, page: usize) -> Result<EditMessage> {
        if !self.queue_views.contains(&id) {
            return Err(EXPIRED.into());
        }
        let Page { embed, rows } = self.queue_page(page);
        // An explicit empty array removes obsolete buttons on a short queue.
        Ok(EditMessage::new().embeds(vec![embed]).components(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::{
        Playback,
        list::{
            Action, parse_action,
            tests::{player, track},
        },
    };
    use discordrs::ComponentType;
    use serde_json::{Value, json};
    use std::time::Duration;

    fn edit(player: &Player, id: MessageId, page: usize) -> Result<Value> {
        let edit = player.queue_edit(id, page)?;
        edit.validate()?;
        Ok(serde_json::to_value(edit)?)
    }

    #[tokio::test]
    async fn empty_and_short_queues_are_compact_and_preserve_repeated_requests() -> Result<()> {
        let mut player = player()?;
        player.radio.last = Some(track(0));
        let mut unknown = track(2);
        unknown.artist.clear();
        unknown.duration = None;
        unknown.title = "Untimed".into();
        for next in [None, Some(track(1)), Some(unknown), Some(track(1))] {
            if let Some(song) = next {
                player.radio.queue.push_back(song);
            }
            let count = player.radio.queue.len();
            let message = player.queue_message();
            message.validate()?;
            let json = serde_json::to_value(message)?;
            assert!(json.get("attachments").is_none());
            assert_eq!(json["components"], json!([]));
            let embed = &json["embeds"][0];
            assert_eq!(embed["color"], 0xfa532f);
            assert_eq!(embed["title"], "Queued requests");
            assert!(embed.get("thumbnail").is_none() && embed.get("image").is_none());
            assert!(
                embed["footer"]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("{count} queued"))
            );
            match count {
                0 => assert_eq!(embed["description"], "The queue is empty."),
                3 => assert_eq!(
                    embed["description"],
                    concat!(
                        "`01`  **Song 1**  `01:23`\n　　DJ\n\n",
                        "`02`  **Untimed**  `--:--`\n\n",
                        "`03`  **Song 1**  `01:23`\n　　DJ"
                    )
                ),
                _ => {}
            }
        }
        assert!(!player.radio.library_loaded());
        Ok(())
    }

    #[tokio::test]
    async fn queue_buttons_reach_every_request_past_the_search_limit() -> Result<()> {
        let mut player = player()?;
        let id = "84".parse()?;
        player.queue_views.push_front(id);
        player.radio.queue.extend((1..=103).map(track));
        let message = player.queue_message();
        message.validate()?;
        let mut view = serde_json::to_value(message)?;
        for page in 0..11 {
            let start = page * 10 + 1;
            let end = (start + 9).min(103);
            let embed = &view["embeds"][0];
            let text = embed["description"].as_str().unwrap();
            assert_eq!(text.matches("**Song ").count(), end - start + 1);
            for number in start..=end {
                assert!(text.contains(&format!("`{number:02}`  **Song {number}**")));
            }
            assert!(
                embed["footer"]["text"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{start}–{end} of 103 queued  •  Oldest first"))
            );
            assert_eq!(view["components"].as_array().unwrap().len(), 1);
            let buttons = &view["components"][0]["components"];
            assert_eq!(buttons.as_array().unwrap().len(), 3);
            assert_eq!(buttons[0]["disabled"], page == 0);
            assert_eq!(buttons[1]["label"], format!("{} / 11", page + 1));
            assert_eq!(buttons[1]["disabled"], true);
            assert_eq!(buttons[2]["disabled"], page == 10);
            let action = |i: usize| {
                parse_action(
                    ComponentType::BUTTON,
                    buttons[i]["custom_id"].as_str().unwrap(),
                    &[],
                )
            };
            if page > 0 {
                assert_eq!(action(0), Some(Action::QueuePage(page - 1)));
            }
            if page < 10 {
                let Some(Action::QueuePage(next)) = action(2) else {
                    panic!("missing Next")
                };
                assert_eq!(next, page + 1);
                view = edit(&player, id, next)?;
            }
        }
        assert_eq!(player.radio.queue.len(), 103);
        Ok(())
    }

    #[tokio::test]
    async fn pages_follow_playback_and_clamp_after_consumption_or_clear() -> Result<()> {
        let mut player = player()?;
        let id = "84".parse()?;
        player.queue_views.push_front(id);
        player.radio.queue.extend((1..=21).map(track));
        let next = player.radio.advance(true).unwrap();
        player.radio.begin(next);
        player.active = Some(Playback {
            stop: Default::default(),
            task: tokio::spawn(std::future::pending()),
            pause: Default::default(),
            position: tokio::sync::watch::channel(Duration::ZERO).1,
        });
        let last = edit(&player, id, 2)?;
        let embed = &last["embeds"][0];
        assert_eq!(embed["author"]["name"], "🔴  ON AIR");
        assert_eq!(embed["title"], "Song 1");
        assert!(
            embed["description"]
                .as_str()
                .unwrap()
                .starts_with("DJ  ·  01:23\n\n**Queued requests**\n\n`11`  **Song 12**")
        );
        assert_eq!(last["components"][0]["components"][1]["label"], "2 / 2");

        player.radio.queue.push_back(track(22));
        player.pause(true);
        let grown = edit(&player, id, 2)?;
        assert_eq!(grown["embeds"][0]["author"]["name"], "⏸️  PAUSED");
        assert!(
            grown["embeds"][0]["footer"]["text"]
                .as_str()
                .unwrap()
                .starts_with("Request 21 of 21")
        );
        assert!(
            grown["embeds"][0]["description"]
                .as_str()
                .unwrap()
                .contains("`21`  **Song 22**")
        );
        player.radio.queue.truncate(10);
        let short = edit(&player, id, usize::MAX)?;
        assert_eq!(short["components"], json!([]));
        assert!(
            short["embeds"][0]["description"]
                .as_str()
                .unwrap()
                .contains("`10`  **Song 11**")
        );
        player.radio.queue.clear();
        let empty = edit(&player, id, 1)?;
        assert_eq!(empty["components"], json!([]));
        assert!(
            empty["embeds"][0]["description"]
                .as_str()
                .unwrap()
                .ends_with("The queue is empty.")
        );
        Ok(())
    }

    #[tokio::test]
    async fn queue_controls_are_read_only_and_scoped_to_the_message() -> Result<()> {
        let mut player = player()?;
        let id = "84".parse()?;
        player.queue_views.push_front(id);
        player.radio.queue.extend((1..=11).map(track));
        player.radio.add(vec![track(1)]);
        assert!(
            parse_action(
                ComponentType::STRING_SELECT,
                "bz:list:requests:0",
                &["0".into()]
            )
            .is_none()
        );
        assert!(parse_action(ComponentType::BUTTON, "bz:list:requests:0", &["0".into()]).is_none());
        assert!(player.apply_list(id, Action::Queue(0)).await.is_err());
        assert!(player.apply_list(id, Action::Page(0)).await.is_err());
        assert!(
            player
                .apply_list("85".parse()?, Action::QueuePage(1))
                .await
                .is_err()
        );
        assert_eq!(player.radio.queue.len(), 11);
        Ok(())
    }

    #[tokio::test]
    async fn ten_long_requests_fit_and_escape_markdown() -> Result<()> {
        let mut player = player()?;
        let mut song = track(1);
        song.title = "`**@everyone\n🦴".repeat(100);
        song.artist = "_".repeat(200);
        song.duration = Some(Duration::MAX);
        player.radio.queue.extend(std::iter::repeat_n(song, 10));
        let message = player.queue_message();
        message.validate()?;
        let json = serde_json::to_value(message)?;
        let text = json["embeds"][0]["description"].as_str().unwrap();
        assert!(text.encode_utf16().count() <= 4096);
        assert!(text.contains("`10`") && text.contains(r"\`\*\*"));
        assert!(!text.contains("@everyone") && !text.contains("private/"));
        assert_eq!(json["components"], json!([]));
        Ok(())
    }
}

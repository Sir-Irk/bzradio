//! Dropdowns use a fixed song order so a shuffle cannot change a selection.
//! Read-only queue pages show the current requests on every click.
mod queue;

use super::{Context, Handler, Input, MessageId, Player, Result, Track};
use crate::{
    display::{format_duration, safe_text},
    radio::Source,
};
use discordrs::{
    ApplicationId, AttachmentId, ButtonStyle, ComponentInteraction, ComponentType, FileAttachment,
    InteractionResponse, SelectOption, UploadId,
    request::{
        AttachmentUpload, ButtonRow, Component, CreateFollowup, CreateMessage, CustomButton,
        EditInteractionResponse, EditMessage, Embed, EmbedAuthor, EmbedFooter, EmbedImage,
        InteractionMessage, MessageAttachment, SelectRow, StringSelect,
    },
};
use std::fmt::Write;

const PAGE_SIZE: usize = 10;
const ROTATION_LIMIT: usize = 25;
pub(crate) const SEARCH_LIMIT: usize = 100;
const HISTORY: usize = 8;
const RECORD: &[u8] = include_bytes!("../../assets/branding/record.png");
const EXPIRED: &str = "These results have expired. Run the command again.";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchKind {
    Find,
    Library,
    YouTube,
    DataApi,
}

impl SearchKind {
    fn remote(self) -> bool {
        matches!(self, Self::YouTube | Self::DataApi)
    }
}

struct Search {
    query: String,
    total: usize,
    kind: SearchKind,
}

pub(super) struct Listing {
    message: MessageId,
    tracks: Vec<Track>,
    search: Option<Search>,
    record: Option<AttachmentId>,
    thumbnail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Page(usize),
    QueuePage(usize),
    Queue(usize),
}

pub(super) struct Control {
    message: MessageId,
    action: Action,
    application: ApplicationId,
    token: String,
}

impl Control {
    pub(super) fn queues_song(&self) -> bool {
        matches!(self.action, Action::Queue(_))
    }
}

fn parse_action(kind: ComponentType, id: &str, values: &[String]) -> Option<Action> {
    let (op, page) = id.strip_prefix("bz:list:")?.split_once(':')?;
    let page = page.parse::<usize>().ok()?;
    match (op, kind, values) {
        ("requests", ComponentType::BUTTON, []) => Some(Action::QueuePage(page)),
        _ if page >= SEARCH_LIMIT.div_ceil(PAGE_SIZE) => None,
        ("page", ComponentType::BUTTON, []) => Some(Action::Page(page)),
        ("queue", ComponentType::STRING_SELECT, [value]) => {
            let index = value.parse::<usize>().ok()?;
            (index / PAGE_SIZE == page).then_some(Action::Queue(index))
        }
        _ => None,
    }
}

impl Handler {
    pub(super) async fn list_click(&self, ctx: &Context, click: &ComponentInteraction) {
        let c = &click.context;
        let (Some(guild), Some(msg), Some(me)) = (c.guild_id, &c.message, self.me.get()) else {
            return;
        };
        if !click.data.custom_id.starts_with("bz:list:")
            || msg.author.as_ref().map(|a| &a.id) != Some(me)
            || c.channel_id != Some(msg.channel_id)
            || !self
                .config
                .stations
                .iter()
                .any(|s| s.guild == guild && s.channel == msg.channel_id)
        {
            return;
        }
        let action = parse_action(
            click.data.component_type,
            &click.data.custom_id,
            &click.data.values,
        );
        let worker = self.workers.lock().await.senders.get(&guild).cloned();
        // Acknowledge before waiting behind a long playlist refresh. Reserve a
        // worker slot first so a busy bot can give an immediate private answer.
        let pending = match (worker, action) {
            (Some(tx), Some(action)) => tx.try_reserve_owned().ok().map(|slot| (slot, action)),
            _ => None,
        };
        let ack = match &pending {
            Some((_, Action::Page(_) | Action::QueuePage(_))) => {
                InteractionResponse::DeferredUpdateMessage
            }
            Some((_, Action::Queue(_))) => InteractionResponse::defer(true),
            None => InteractionResponse::reply(
                InteractionMessage::new()
                    .content("Results unavailable. Run the command again.")
                    .ephemeral(true),
            ),
        };
        if ctx
            .http
            .create_interaction_response(c.id, &c.token, &ack)
            .await
            .is_err()
        {
            log_error!("Could not acknowledge the list interaction.");
            return;
        }
        if let Some((slot, action)) = pending {
            slot.send(Input::List(Control {
                message: msg.id,
                action,
                application: c.application_id,
                token: c.token.clone(),
            }));
        }
    }
}

// Titles and uploaders are untrusted text inside Discord markdown.
fn markdown(text: &str, limit: usize) -> String {
    let mut out = String::new();
    // Count the escape itself so ten rows fit even with punctuation-heavy titles.
    let mut remaining = limit;
    for ch in safe_text(text, limit).chars() {
        let escape = matches!(
            ch,
            '\\' | '`' | '*' | '_' | '~' | '|' | '[' | ']' | '<' | '>'
        );
        let units = ch.len_utf16() + usize::from(escape);
        if units > remaining {
            break;
        }
        remaining -= units;
        if escape {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn title(track: &Track) -> &str {
    let name = track.title.trim();
    if let Some((artist, song)) = name.split_once(" - ")
        && artist.eq_ignore_ascii_case(track.artist.trim())
        && !song.trim().is_empty()
    {
        return song.trim();
    }
    if name.is_empty() { "Untitled" } else { name }
}

fn duration(track: &Track) -> String {
    track
        .duration
        .map(format_duration)
        .unwrap_or_else(|| "--:--".into())
}

fn pagination(op: &str, page: usize, pages: usize) -> Component {
    let button = |target: usize, label: &str, disabled: bool| {
        let mut button =
            CustomButton::new(ButtonStyle::SECONDARY, format!("bz:list:{op}:{target}"));
        button.label = Some(label.into());
        button.disabled = Some(disabled);
        button
    };
    let mut counter = CustomButton::new(ButtonStyle::SECONDARY, "bz:list:counter");
    counter.label = Some(format!("{} / {pages}", page + 1));
    counter.disabled = Some(true);
    ButtonRow::new()
        .add_button(button(page.saturating_sub(1), "‹  Previous", page == 0))
        .add_button(counter)
        .add_button(button(page + 1, "Next  ›", page + 1 == pages))
        .into()
}

struct Page {
    embed: Embed,
    rows: Vec<Component>,
}

impl Page {
    fn message(self) -> CreateMessage {
        CreateMessage::new()
            .embeds(vec![self.embed])
            .components(self.rows)
    }
}

fn header(
    playing: Option<(&Track, bool)>,
    search: Option<&Search>,
    heading: &str,
) -> (Embed, String) {
    let mut embed = Embed::new();
    embed.color = Some(0xfa532f);
    let mut text = String::new();
    if let Some(search) = search {
        embed.author = Some(EmbedAuthor::new(match search.kind {
            SearchKind::Find => "🔎  SEARCH RESULTS",
            SearchKind::Library => "🎵  LIBRARY SUGGESTIONS",
            SearchKind::YouTube => "▶️  YOUTUBE SUGGESTIONS",
            SearchKind::DataApi => "YouTube",
        }));
        if search.kind != SearchKind::DataApi {
            embed.title = Some(format!("“{}”", markdown(&search.query, 120)));
        }
    } else if let Some((track, paused)) = playing {
        embed.author = Some(EmbedAuthor::new(if paused {
            "⏸️  PAUSED"
        } else {
            "🔴  ON AIR"
        }));
        embed.title = Some(markdown(title(track), 120));
        if !track.artist.is_empty() {
            text.push_str(&markdown(&track.artist, 96));
            text.push_str("  ·  ");
        }
        writeln!(text, "{}\n\n**{heading}**", duration(track)).unwrap();
    } else {
        embed.author = Some(EmbedAuthor::new("📻  THE BONE ZONE RADIO"));
        embed.title = Some(heading.into());
    }
    (embed, text)
}

fn song_row(
    text: &mut String,
    index: usize,
    track: &Track,
    select: Option<&mut StringSelect>,
    link: Option<&str>,
) {
    let number = index + 1;
    let name = title(track);
    let time = duration(track);
    let artist = track.artist.trim();
    if !text.is_empty() {
        text.push('\n');
    }
    let label = markdown(name, 120);
    if let Some(url) = link {
        writeln!(text, "`{number:02}`  **[{label}]({url})**  `{time}`").unwrap();
    } else {
        writeln!(text, "`{number:02}`  **{label}**  `{time}`").unwrap();
    }
    if !artist.is_empty() {
        writeln!(text, "　　{}", markdown(artist, 96)).unwrap();
    }
    if let Some(select) = select {
        let mut choice = SelectOption::new(
            &format!("{number:02}  ·  {}", safe_text(name, 90)),
            &index.to_string(),
        );
        choice.description = Some(if artist.is_empty() {
            time
        } else {
            safe_text(&format!("{time}  ·  {artist}"), 100)
        });
        select.options.push(choice);
    }
}

// The offline API preview uses the full title and channel. Escape Discord
// markup without stripping artist prefixes or inventing shorter titles.
// The picker contains station controls only and refers to the numbered links.
fn api_row(
    text: &mut String,
    index: usize,
    track: &Track,
    select: &mut StringSelect,
) -> Option<()> {
    fn escape(value: &str) -> String {
        let mut escaped = String::new();
        for c in value.chars() {
            if "\\`*_~|[]<>@".contains(c) {
                escaped.push('\\');
            }
            escaped.push(c);
        }
        escaped
    }
    let number = index + 1;
    writeln!(
        text,
        "`{number:02}`  [{}]({}) · {}",
        escape(&track.title),
        track.link()?,
        escape(&track.artist)
    )
    .ok()?;
    select.options.push(SelectOption::new(
        &format!("Queue result {number:02}"),
        &index.to_string(),
    ));
    (text.encode_utf16().count() <= 4096).then_some(())
}

fn render(
    tracks: &[Track],
    page: usize,
    playing: Option<(&Track, bool)>,
    search: Option<&Search>,
) -> Option<Page> {
    let pages = tracks.len().div_ceil(PAGE_SIZE);
    if page >= pages {
        return None;
    }
    let start = page * PAGE_SIZE;
    let end = (start + PAGE_SIZE).min(tracks.len());
    let (mut embed, mut text) = header(playing, search, "Next in rotation");
    let mut select = StringSelect::new(format!("bz:list:queue:{page}"));
    select.placeholder = Some("Queue a song…".into());
    for (i, track) in tracks.iter().enumerate().take(end).skip(start) {
        if search.is_some_and(|s| s.kind == SearchKind::DataApi) {
            api_row(&mut text, i, track, &mut select)?;
            continue;
        }
        let link = search
            .filter(|s| s.kind == SearchKind::YouTube)
            .and_then(|_| track.link());
        song_row(&mut text, i, track, Some(&mut select), link.as_deref());
    }
    embed.description = Some(text.trim_end().to_owned());
    let first = start + 1;
    let range = match search {
        Some(s) if s.total == 1 => "1 match".into(),
        Some(s) if pages == 1 => format!("{} matches", s.total),
        Some(s) if s.total > tracks.len() => format!(
            "Matches {first}–{end} of {}  •  Showing the top {}",
            s.total,
            tracks.len()
        ),
        Some(s) => format!("Matches {first}–{end} of {}", s.total),
        None => format!("Songs {first}–{end} of {}", tracks.len()),
    };
    embed.footer = Some(EmbedFooter::new(format!("{range}  •  The Bone Zone Radio")));
    let mut rows = vec![SelectRow::new(select).into()];
    if search.is_none() || pages > 1 {
        rows.push(pagination("page", page, pages));
    }
    Some(Page { embed, rows })
}

impl Player {
    pub(super) fn expire_listings(&mut self, now: i64) {
        // Never remove a single row and silently shift the stored indices.
        self.lists
            .retain(|list| list.tracks.iter().all(|t| t.valid_at(now)));
    }

    fn list_playing(&self) -> Option<(&Track, bool)> {
        Some((
            self.radio.last.as_ref()?,
            *self.active.as_ref()?.pause.borrow(),
        ))
    }

    pub(crate) async fn post_list(&mut self) -> Result<()> {
        let tracks = (1..=self.radio.songs.len().min(ROTATION_LIMIT))
            .filter_map(|n| self.radio.relative(n, false).cloned())
            .collect();
        self.post_listing(tracks, None).await
    }

    pub(crate) async fn post_find(&mut self, query: &str) -> Result<()> {
        let matches = self.radio.find(query);
        if matches.is_empty() {
            return Err("No close matches. Try fewer words or a different artist or title.".into());
        }
        let total = matches.len();
        let tracks = matches.into_iter().take(SEARCH_LIMIT).cloned().collect();
        self.post_search(query, SearchKind::Find, tracks, total)
            .await
    }

    pub(crate) async fn post_search(
        &mut self,
        query: &str,
        kind: SearchKind,
        tracks: Vec<Track>,
        total: usize,
    ) -> Result<()> {
        let search = Search {
            query: query.into(),
            total,
            kind,
        };
        self.post_listing(tracks, Some(search)).await
    }

    async fn post_with_record(&self, page: Page) -> Result<discordrs::Message> {
        let Page { mut embed, rows } = page;
        embed.thumbnail = Some(EmbedImage::new("attachment://record.png"));
        let body = CreateMessage::new()
            .embeds(vec![embed.clone()])
            .components(rows.clone())
            .attachments(vec![
                AttachmentUpload::new(UploadId::new(0))
                    .filename("record.png")
                    .into(),
            ]);
        let file = FileAttachment::new("record.png", RECORD).with_content_type("image/png");
        let channel = self.station.channel;
        let http = &self.ctx.http;
        let msg = match http
            .create_message_with_files(channel, &body, &[file])
            .await
        {
            Ok(msg) => msg,
            Err(err) if err.discord_code() == Some(50013) => {
                embed.thumbnail = None;
                http.create_message(channel, &Page { embed, rows }.message())
                    .await?
            }
            Err(err) => return Err(err.into()),
        };
        Ok(msg)
    }

    async fn post_listing(&mut self, tracks: Vec<Track>, search: Option<Search>) -> Result<()> {
        let page =
            render(&tracks, 0, self.list_playing(), search.as_ref()).ok_or("No tracks found.")?;
        let offline = self.station.library.uses_api();
        #[cfg(test)]
        let offline = offline || self.offline_voice.is_some();
        if offline {
            let message = self.offline_message(page.message())?;
            self.lists.push_front(Listing {
                message,
                tracks,
                search,
                record: None,
                thumbnail: None,
            });
            self.lists.truncate(HISTORY);
            return Ok(());
        }
        let msg = if search.as_ref().is_some_and(|s| s.kind != SearchKind::Find) {
            self.ctx
                .http
                .create_message(self.station.channel, &page.message())
                .await?
        } else {
            self.post_with_record(page).await?
        };
        self.lists.push_front(Listing {
            message: msg.id,
            tracks,
            search,
            record: msg
                .attachments
                .iter()
                .find(|a| a.filename == "record.png")
                .map(|a| a.id),
            thumbnail: msg
                .embeds
                .first()
                .and_then(|embed| embed.thumbnail.as_ref())
                .map(|image| image.url.clone()),
        });
        self.lists.truncate(HISTORY);
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn offline_pick(&mut self, index: usize) -> Result<()> {
        let id = self.lists.front().ok_or(EXPIRED)?.message;
        self.apply_list(id, Action::Queue(index)).await?;
        Ok(())
    }

    async fn apply_list(&mut self, id: MessageId, action: Action) -> Result<Option<String>> {
        self.expire_catalog();
        let listing = || self.lists.iter().find(|l| l.message == id).ok_or(EXPIRED);
        let edit = match action {
            Action::QueuePage(page) => self.queue_edit(id, page)?,
            Action::Page(page) => {
                let list = listing()?;
                let Page { mut embed, rows } = render(
                    &list.tracks,
                    page,
                    self.list_playing(),
                    list.search.as_ref(),
                )
                .ok_or(EXPIRED)?;
                let mut edit = EditMessage::new().components(rows);
                embed.thumbnail = list.thumbnail.as_ref().map(EmbedImage::new);
                if let Some(record) = list.record {
                    embed
                        .thumbnail
                        .get_or_insert_with(|| EmbedImage::new("attachment://record.png"));
                    edit = edit.attachments(vec![MessageAttachment::keep(record)]);
                }
                edit.embeds(vec![embed])
            }
            Action::Queue(index) => {
                let list = listing()?;
                let selected = list.tracks.get(index).ok_or(EXPIRED)?;
                // Only YouTube suggestions can queue outside the rotation.
                // The click selects a stored result by index, never by URL.
                let track = if let Some(search) = list.search.as_ref().filter(|s| s.kind.remote()) {
                    if !self.station.library.youtube
                        || (search.kind == SearchKind::DataApi) != self.station.library.uses_api()
                        || !matches!(selected.source, Source::Youtube(_))
                    {
                        return Err(EXPIRED.into());
                    }
                    selected
                } else {
                    self.radio
                        .songs
                        .iter()
                        .find(|t| t.source == selected.source)
                        .ok_or("That track is no longer in rotation. Open a fresh list.")?
                };
                self.radio.queue.push_back(track.clone());
                return Ok(Some(format!(
                    "Queued **{}** • {} waiting",
                    markdown(title(track), 160),
                    self.radio.queue.len()
                )));
            }
        };
        if self.station.library.uses_api() {
            edit.validate()?;
            return Ok(None);
        }
        self.ctx
            .http
            .edit_message(self.station.channel, id, &edit)
            .await?;
        Ok(None)
    }

    pub(super) async fn handle_list(&mut self, control: Control) {
        let text = match self.apply_list(control.message, control.action).await {
            Ok(None) => return,
            Ok(Some(confirmation)) => confirmation,
            Err(err) if err.is::<discordrs::DiscordError>() => {
                "Could not edit this list. Open a fresh one.".into()
            }
            Err(err) => err.to_string(),
        };
        self.list_response(control, text).await;
    }

    pub(super) async fn list_response(&self, control: Control, text: String) {
        if self.station.library.uses_api() {
            self.reply(&text).await;
            return;
        }
        let http = &self.ctx.http;
        let sent = match control.action {
            Action::Queue(_) => {
                http.edit_original_interaction_response_with_application_id(
                    control.application,
                    &control.token,
                    &EditInteractionResponse::new().content(text),
                )
                .await
            }
            Action::Page(_) | Action::QueuePage(_) => {
                http.create_followup_message_with_application_id(
                    control.application,
                    &control.token,
                    &CreateFollowup::new().content(text).ephemeral(true),
                )
                .await
            }
        };
        if sent.is_err() {
            log_error!("Could not send the private list response.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    pub(super) fn track(index: usize) -> Track {
        Track {
            api_fetched: None,
            source: Source::File(format!("private/{index}.wav").into()),
            title: format!("DJ - Song {index}"),
            artist: "DJ".into(),
            duration: Some(Duration::from_secs(83)),
        }
    }

    fn video(index: usize) -> Track {
        Track {
            api_fetched: None,
            source: Source::Youtube(format!("{index:011}").parse().unwrap()),
            ..track(index)
        }
    }

    #[test]
    fn youtube_suggestions_link_titles_and_offer_the_same_numbered_choices() -> Result<()> {
        let mut tracks: Vec<_> = (1..=10).map(video).collect();
        tracks[0].title = "DJ - [live](url) **@everyone**\n🎧".repeat(20);
        tracks[0].duration = None;
        let search = Search {
            query: "mr indianapolis".into(),
            total: tracks.len(),
            kind: SearchKind::YouTube,
        };
        let message = render(&tracks, 0, Some((&track(0), false)), Some(&search))
            .unwrap()
            .message();
        message.validate()?;
        let json = serde_json::to_value(message)?;
        let embed = &json["embeds"][0];
        assert_eq!(embed["author"]["name"], "▶️  YOUTUBE SUGGESTIONS");
        assert_eq!(embed["title"], "“mr indianapolis”");
        assert!(embed.get("thumbnail").is_none() && json.get("attachments").is_none());
        let text = embed["description"].as_str().unwrap();
        assert!(!text.contains("@everyone") && text.contains(r"\[live\]"));
        assert!(text.contains("`--:--`"));
        assert_eq!(
            text.matches("](https://www.youtube.com/watch?v=").count(),
            10
        );
        assert!(
            text.contains(
                "`10`  **[Song 10](https://www.youtube.com/watch?v=00000000010)**  `01:23`"
            )
        );
        assert_eq!(json["components"].as_array().unwrap().len(), 1);
        let select = &json["components"][0]["components"][0];
        let option = &select["options"][9];
        assert_eq!(option["label"], "10  ·  Song 10");
        assert_eq!(option["description"], "01:23  ·  DJ");
        assert_eq!(
            parse_action(
                ComponentType::STRING_SELECT,
                select["custom_id"].as_str().unwrap(),
                &[option["value"].as_str().unwrap().into()]
            ),
            Some(Action::Queue(9))
        );
        Ok(())
    }

    #[test]
    fn api_picker_uses_the_full_title_per_link_and_only_numbered_station_controls() -> Result<()> {
        let tracks = [video(2), video(1)];
        let search = Search {
            query: "SECRET".into(),
            total: 2,
            kind: SearchKind::DataApi,
        };
        let message = render(&tracks, 0, None, Some(&search)).unwrap().message();
        message.validate()?;
        let data = serde_json::to_value(message)?;
        assert!(!data.to_string().contains("SECRET"));
        let embed = &data["embeds"][0];
        assert_eq!(embed["author"]["name"], "YouTube");
        let text = embed["description"].as_str().unwrap();
        assert!(
            text.starts_with(
                "`01`  [DJ - Song 2](https://www.youtube.com/watch?v=00000000002) · DJ"
            )
        );
        let options = &data["components"][0]["components"][0]["options"];
        assert_eq!(options[0]["label"], "Queue result 01");
        assert_eq!(options[0]["value"], "0");
        assert!(render(&tracks, 1, None, Some(&search)).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn only_youtube_suggestions_can_queue_a_stored_video_outside_rotation() -> Result<()> {
        let mut player = player()?;
        player.station.library.youtube = true;
        let id = "84".parse()?;
        player.lists.push_front(Listing {
            message: id,
            tracks: vec![video(1), video(2), track(3)],
            search: Some(Search {
                query: "test".into(),
                total: 3,
                kind: SearchKind::YouTube,
            }),
            thumbnail: None,
            record: None,
        });
        player.radio.add(vec![track(99)]);
        player.radio.queue.push_back(track(0));
        let reply = player.apply_list(id, Action::Queue(1)).await?.unwrap();
        assert!(reply.contains("Song 2") && reply.contains("2 waiting"));
        assert_eq!(player.radio.queue[0].source, track(0).source);
        assert_eq!(player.radio.queue[1].source, video(2).source);
        assert_eq!(player.radio.songs.len(), 1);
        for bad_index in [2, 3] {
            assert!(
                player
                    .apply_list(id, Action::Queue(bad_index))
                    .await
                    .is_err()
            );
        }
        player.station.library.youtube = false;
        assert!(player.apply_list(id, Action::Queue(0)).await.is_err());
        player.station.library.youtube = true;
        for kind in [SearchKind::Library, SearchKind::Find] {
            player.lists[0].search.as_mut().unwrap().kind = kind;
            assert!(player.apply_list(id, Action::Queue(0)).await.is_err());
        }
        assert_eq!(player.radio.queue.len(), 2);
        Ok(())
    }

    #[test]
    fn pages_have_matching_numbers_controls_and_bounds() -> Result<()> {
        let tracks: Vec<_> = (1..=25).map(track).collect();
        assert!(render(&[], 0, None, None).is_none());
        assert!(render(&tracks, 3, None, None).is_none());
        for page in 0..3 {
            let view = render(&tracks, page, Some((&track(0), false)), None).unwrap();
            let msg = CreateMessage::new()
                .embeds(vec![view.embed])
                .components(view.rows);
            msg.validate()?;
            let json = serde_json::to_value(&msg)?;
            assert!(!json.to_string().contains("private/"));
            let embed = &json["embeds"][0];
            assert_eq!(embed["author"]["name"], "🔴  ON AIR");
            assert_eq!(embed["title"], "Song 0");
            let menu = &json["components"][0]["components"][0];
            let options = menu["options"].as_array().unwrap();
            assert_eq!(options.len(), if page == 2 { 5 } else { 10 });
            let first = page * 10 + 1;
            let last = (first + 9).min(tracks.len());
            assert!(
                embed["footer"]["text"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("Songs {first}–{last} of 25"))
            );
            for (i, option) in options.iter().enumerate() {
                let index = page * 10 + i;
                let values = [option["value"].as_str().unwrap().to_owned()];
                assert_eq!(
                    parse_action(
                        ComponentType::STRING_SELECT,
                        menu["custom_id"].as_str().unwrap(),
                        &values
                    ),
                    Some(Action::Queue(index))
                );
                let label = format!("{:02}  ·  Song {}", index + 1, index + 1);
                assert_eq!(option["label"], label);
                assert!(embed["description"].as_str().unwrap().contains(&format!(
                    "`{:02}`  **Song {}**  `01:23`",
                    index + 1,
                    index + 1
                )));
            }
            let buttons = &json["components"][1]["components"];
            assert_eq!(buttons[0]["disabled"], page == 0);
            assert_eq!(buttons[1]["disabled"], true);
            assert_eq!(buttons[1]["label"], format!("{} / 3", page + 1));
            assert_eq!(buttons[2]["disabled"], page == 2);
            if page < 2 {
                assert_eq!(
                    parse_action(
                        ComponentType::BUTTON,
                        buttons[2]["custom_id"].as_str().unwrap(),
                        &[]
                    ),
                    Some(Action::Page(page + 1))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn search_pages_keep_the_query_and_select_tracks_beyond_the_rotation_limit() -> Result<()> {
        let tracks: Vec<_> = (1..=33).map(track).collect();
        let search = Search {
            query: "CHVCHES".into(),
            total: tracks.len(),
            kind: SearchKind::Find,
        };
        let last = render(&tracks, 3, Some((&track(0), false)), Some(&search)).unwrap();
        let msg = CreateMessage::new()
            .embeds(vec![last.embed])
            .components(last.rows);
        msg.validate()?;
        let json = serde_json::to_value(msg)?;
        let embed = &json["embeds"][0];
        assert_eq!(embed["title"], "“CHVCHES”");
        assert!(
            embed["footer"]["text"]
                .as_str()
                .unwrap()
                .contains("31–33 of 33")
        );
        assert!(
            embed["description"]
                .as_str()
                .unwrap()
                .contains("**Song 33**")
        );
        let menu = &json["components"][0]["components"][0];
        assert_eq!(menu["options"][2]["value"], "32");
        assert_eq!(
            parse_action(
                ComponentType::STRING_SELECT,
                menu["custom_id"].as_str().unwrap(),
                &["32".into()]
            ),
            Some(Action::Queue(32))
        );
        assert_eq!(json["components"][1]["components"][1]["label"], "4 / 4");
        assert_eq!(json["components"][1]["components"][2]["disabled"], true);
        assert!(render(&tracks, 4, None, Some(&search)).is_none());
        Ok(())
    }

    #[test]
    fn search_escapes_queries_and_only_pages_when_necessary() -> Result<()> {
        let mut search = Search {
            query: "**@everyone**\n🦴".repeat(50),
            total: 1,
            kind: SearchKind::Find,
        };
        let one = render(&[track(1)], 0, None, Some(&search)).unwrap();
        let title = one.embed.title.as_deref().unwrap();
        assert!(!title.contains("@everyone"));
        assert!(title.contains(r"\*\*"));
        assert_eq!(one.rows.len(), 1);
        CreateMessage::new()
            .embeds(vec![one.embed])
            .components(one.rows)
            .validate()?;
        search.total = 123;
        let tracks: Vec<_> = (1..=SEARCH_LIMIT).map(track).collect();
        let last = render(&tracks, 9, None, Some(&search)).unwrap();
        assert!(render(&tracks, 10, None, Some(&search)).is_none());
        let footer = &last.embed.footer.as_ref().unwrap().text;
        assert!(footer.contains("91–100 of 123"));
        assert!(footer.contains("Showing the top 100"));
        let rows = serde_json::to_value(last.rows)?;
        let menu = &rows[0]["components"][0];
        assert_eq!(menu["options"][9]["value"], "99");
        assert_eq!(
            parse_action(
                ComponentType::STRING_SELECT,
                menu["custom_id"].as_str().unwrap(),
                &["99".into()]
            ),
            Some(Action::Queue(99))
        );
        Ok(())
    }

    #[test]
    fn unusual_titles_fit_discord_and_cannot_break_the_rows() -> Result<()> {
        let mut song = track(0);
        song.title = "`**@everyone\n🦴".repeat(100);
        song.artist = "[name](url)".repeat(80);
        song.duration = None;
        let songs = vec![song.clone(); PAGE_SIZE];
        for state in [None, Some((&song, true))] {
            let page = render(&songs, 0, state, None).unwrap();
            let text = page.embed.description.as_ref().unwrap();
            assert!(text.contains("--:--") && !text.contains("@everyone"));
            assert!(text.contains(r"\`\*\*"));
            assert!(text.encode_utf16().count() <= 4096);
            if state.is_some() {
                assert!(page.embed.author.as_ref().unwrap().name.contains("PAUSED"));
            } else {
                assert_eq!(page.embed.title.as_deref(), Some("Next in rotation"));
            }
            CreateMessage::new()
                .embeds(vec![page.embed])
                .components(page.rows)
                .validate()?;
        }
        Ok(())
    }

    #[test]
    fn full_page_of_escaped_titles_fits_and_keeps_all_ten_choices() -> Result<()> {
        let mut song = track(0);
        song.title = "*".repeat(200);
        song.artist = "_".repeat(200);
        let songs = vec![song.clone(); 10];
        let search = Search {
            query: "ten".into(),
            total: 10,
            kind: SearchKind::Find,
        };
        for header in [None, Some(&search)] {
            let page = render(&songs, 0, Some((&song, false)), header).unwrap();
            let description = page.embed.description.as_deref().unwrap();
            assert!(description.encode_utf16().count() <= 4096);
            assert!(description.contains("`10`"));
            let msg = CreateMessage::new()
                .embeds(vec![page.embed])
                .components(page.rows);
            msg.validate()?;
            let json = serde_json::to_value(msg)?;
            let rows = json["components"].as_array().unwrap();
            if header.is_some() {
                assert_eq!(rows.len(), 1);
            }
            let options = rows[0]["components"][0]["options"].as_array().unwrap();
            assert_eq!(options.len(), 10);
            assert_eq!(options[9]["value"], "9");
        }
        Ok(())
    }

    #[test]
    fn controls_reject_unrelated_or_invalid_values() {
        let select = ComponentType::STRING_SELECT;
        assert!(parse_action(select, "bz:list:queue:0", &["10".into()]).is_none());
        assert!(parse_action(select, "bz:list:queue:1", &["9".into()]).is_none());
        assert!(parse_action(select, "bz:list:queue:1", &[]).is_none());
        assert!(parse_action(select, "bz:list:queue:0", &["1".into(), "2".into()]).is_none());
        assert!(parse_action(ComponentType::BUTTON, "bz:list:page:10", &[]).is_none());
        assert!(parse_action(ComponentType::BUTTON, "other:page:0", &[]).is_none());
    }

    pub(super) fn player() -> Result<Player> {
        let mut config: super::super::Config =
            serde_json::from_str(include_str!("../../radio.example.json"))?;
        let http = discordrs::RestClient::builder("test", None)
            .api_base("offline://test")
            .build()?;
        let ctx = Context::new(http.into(), Default::default());
        let (player, _tx) = Player::new(
            ctx,
            "42".parse()?,
            config.stations.remove(0),
            Default::default(),
        );
        Ok(player)
    }

    #[tokio::test]
    async fn selection_follows_the_displayed_source_after_rotation_changes() -> Result<()> {
        let mut player = player()?;
        let id = "84".parse()?;
        player.lists.push_front(Listing {
            message: id,
            tracks: vec![track(1), track(2)],
            search: None,
            record: None,
            thumbnail: None,
        });
        player.radio.add(vec![track(2), track(3), track(1)]);
        player.radio.jump(1, false);
        let reply = player.apply_list(id, Action::Queue(1)).await?.unwrap();
        assert!(reply.contains("Song 2"));
        assert_eq!(player.radio.queue[0].source, track(2).source);
        assert!(player.apply_list(id, Action::Queue(3)).await.is_err());
        assert!(
            player
                .apply_list("85".parse()?, Action::Page(0))
                .await
                .is_err()
        );
        player.radio.clear();
        assert!(player.apply_list(id, Action::Queue(0)).await.is_err());
        assert_eq!(player.radio.queue.len(), 1);
        Ok(())
    }
}

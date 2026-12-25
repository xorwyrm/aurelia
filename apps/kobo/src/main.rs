//! Aurelia for Kobo: the music on a Jellyfin server, through Bluetooth.
//!
//! The runtime does the fetching and the playing. Jellyfin converts each song
//! to Opus, which arrives whole in a couple of seconds and is kept on the
//! application's shelf. The next song is fetched while one plays and handed to
//! the runtime, which runs one into the other without a gap (a change to
//! Cobalt that its installer applies). The panel is asked where the sound is
//! once a second, which is what moves the lyrics and notices the next song.

mod api;

use api::{Account, Entry, Found, Line, Moment, Song};
use kobo_sdk::audio::{clock, AudioMetadata, AudioPlayer};
use kobo_sdk::keyboard::{TextEntry, Typing};
use kobo_sdk::{
    action_id, cache_key, ActionId, AudioPlaybackState, BannerLevel, BluetoothDeviceKind, Context,
    DeviceError, DeviceRequest, DeviceResult, Glyph, KoboApp, ParagraphPresentation, PictureHandle,
    Position, QuoteRole, RichTextSpan, RowLead, Screen, ScreenBuilder, ShelfProgress, ShelfUpload,
    StoreResult, Task, TaskError, TaskId, TaskOutcome, TextPresentation, TextScale, TilePicture,
};
use kobo_ui::TileShape;
use std::collections::{HashMap, HashSet, VecDeque};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const APP: &str = "aurelia";
/// Server, token and user, written by `sign-in.sh` after a Quick Connect.
const ACCOUNT: &str = "account-v1";
const ALBUMS: &str = "albums-v1";
const ARTISTS: &str = "artists-v1";
const PLAYLISTS: &str = "playlists-v1";

const TABS: [(&str, &str, Glyph); 4] = [
    ("tab-albums", "Albums", Glyph::Grid),
    ("tab-artists", "Artists", Glyph::Person),
    ("tab-playlists", "Playlists", Glyph::Folder),
    ("tab-search", "Search", Glyph::Search),
];
const PREVIOUS_PAGE: &str = "page-previous";
const NEXT_PAGE: &str = "page-next";
const NOW: &str = "now-playing";
const SORT: &str = "sort";
const RETRY: &str = "retry";
const SEARCH: &str = "search-field";
const PLAY_ALL: &str = "play-all";
const SHUFFLE: &str = "shuffle-all";
const PLAY: &str = "play";
const PREVIOUS: &str = "song-previous";
const NEXT: &str = "song-next";
const LIKE: &str = "like";
const LYRICS: &str = "lyrics";
const QUEUE: &str = "queue";
const OUTPUT: &str = "output";
const PLAY_NEXT: &str = "menu-play-next";
const PLAY_LAST: &str = "menu-play-last";
const QUIETER: &str = "quieter";
const LOUDER: &str = "louder";
/// The embedded player's own control, pressed on its behalf.
const PLAYER_OUTPUT: &str = "audio-output";

/// A line is lit a little before it is sung: the panel takes most of this to
/// draw it.
const LEAD_MS: u32 = 500;
const VOLUME_STEP: u8 = 5;
/// The runtime runs four tasks at once for an application. Two are left for
/// the clocks this and the embedded player keep.
const MAX_FETCHES: usize = 2;
const MAX_TRIES: u32 = 3;
/// How many songs stay on the shelf, at up to 4 MB each.
const KEPT_SONGS: usize = 40;
const KEPT_PICTURES: usize = 48;
const BIG_COVER: u32 = 760;
const COVER_MM: u16 = 60;
/// How long the volume stays up after it was last changed.
const VOLUME_SHOWN: Duration = Duration::from_secs(3);
/// How often the clock on the player moves. The runtime repaints only the
/// digits and the end of the bar, which is no more than the panel can take.
const CLOCK_MS: u32 = 1_000;
const REPORT_SECONDS: u32 = 30;
/// How many readings may find nothing playing before they stop, so a paused
/// song lets the reader sleep. Any tap starts them again.
const QUIET_TICKS: u32 = 300;
/// Back restarts a song that has been playing longer than this.
const RESTART_MS: u32 = 5_000;
const AWAKE: Duration = Duration::from_secs(180);
const AWAKE_SECONDS: u32 = 60;

#[derive(Clone, Debug, Eq, PartialEq)]
enum Place {
    Tab(usize),
    Artist {
        id: String,
        name: String,
    },
    Songs {
        list: List,
        name: String,
    },
    Now,
    Lyrics,
    Queue,
    /// The embedded player's list of headphones and speakers.
    Outputs,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum List {
    Album(String),
    Playlist(String),
    Liked,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Want {
    Albums,
    Artists,
    Playlists,
    AlbumsBy(String),
    Songs(List),
    Search(String),
    Cover {
        id: String,
        big: bool,
    },
    Lyrics(String),
    Audio {
        song: Song,
        tries: u32,
    },
    Like {
        song: String,
        liked: bool,
    },
    Report {
        moment: Moment,
        song: String,
        ms: u32,
        paused: bool,
    },
}

#[derive(Default)]
enum Loaded<T> {
    #[default]
    Not,
    Here(T),
    Failed(TaskError),
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts, not alternate states"
)]
struct Aurelia {
    account: Option<Account>,
    account_read: bool,
    /// Where the owner is, and the page of it, innermost last.
    places: Vec<(Place, usize)>,
    by_name: bool,
    albums: Loaded<Vec<Entry>>,
    artists: Loaded<Vec<Entry>>,
    playlists: Loaded<Vec<Entry>>,
    albums_by: (String, Loaded<Vec<Entry>>),
    songs: (Option<List>, Loaded<Vec<Song>>),
    typing: TextEntry,
    searched: String,
    found: Loaded<Vec<Found>>,
    /// The row whose menu is open.
    menu: Option<usize>,

    wants: VecDeque<Want>,
    fetching: Vec<(TaskId, Want)>,

    pictures: HashMap<String, TilePicture>,
    picture_order: VecDeque<String>,
    next_picture: u32,
    /// Covers asked for, from the store or from Jellyfin.
    pending: HashSet<String>,
    /// Covers that did not come, so they are not asked for on every drawing.
    missing: HashSet<String>,
    /// Covers the panel has room for now. Others are not worth fetching.
    visible: HashSet<String>,

    queue: Vec<Song>,
    at: usize,
    player: Option<AudioPlayer>,
    /// The song to play as soon as it is on the shelf.
    starting: bool,
    /// The song the runtime carries on into by itself when this one ends.
    queued: Option<String>,
    /// Where the sound was last seen, and whether it was asked to move: the
    /// position starting over is how the next song is seen to have begun.
    last_ms: u32,
    seeking: bool,
    /// The volume as last asked for, and how many answers to that are still
    /// to come. Until they have, a reading says what it used to be.
    volume: u8,
    volume_asked: u32,
    /// When the volume was last changed, while it is still on show, and the
    /// nap at the end of which it is taken down.
    volume_shown: Option<Instant>,
    volume_nap: Option<TaskId>,
    output: bool,
    kept: VecDeque<String>,
    uploads: VecDeque<(String, ShelfUpload)>,
    lyrics: (String, Loaded<Vec<Line>>),
    lyric_pages: Vec<Vec<usize>>,
    /// Whether the lyrics turn with the song, until a page is turned by hand.
    following: bool,
    lit: Option<usize>,
    /// The clock as it was last drawn, in steps of `CLOCK_MS`.
    clock: u32,
    notice: Option<String>,

    tick: Option<TaskId>,
    ticks: u32,
    quiet: u32,
    front: bool,
    /// Whether the reader is going to sleep, when nothing new may be asked.
    suspended: bool,
}

impl Default for Aurelia {
    fn default() -> Self {
        Self {
            account: None,
            account_read: false,
            places: vec![(Place::Tab(0), 0)],
            by_name: false,
            albums: Loaded::Not,
            artists: Loaded::Not,
            playlists: Loaded::Not,
            albums_by: (String::new(), Loaded::Not),
            songs: (None, Loaded::Not),
            typing: TextEntry::new().opened_by(SEARCH),
            searched: String::new(),
            found: Loaded::Not,
            menu: None,
            wants: VecDeque::new(),
            fetching: Vec::new(),
            pictures: HashMap::new(),
            picture_order: VecDeque::new(),
            next_picture: 1,
            pending: HashSet::new(),
            missing: HashSet::new(),
            visible: HashSet::new(),
            queue: Vec::new(),
            at: 0,
            player: None,
            starting: false,
            queued: None,
            last_ms: 0,
            seeking: false,
            volume: 0,
            volume_asked: 0,
            volume_shown: None,
            volume_nap: None,
            output: false,
            kept: VecDeque::new(),
            uploads: VecDeque::new(),
            lyrics: (String::new(), Loaded::Not),
            lyric_pages: Vec::new(),
            following: true,
            lit: None,
            clock: 0,
            notice: None,
            tick: None,
            ticks: 0,
            quiet: 0,
            front: true,
            suspended: false,
        }
    }
}

fn row(index: usize) -> String {
    format!("row-{index}")
}

fn row_menu(index: usize) -> String {
    format!("row-menu-{index}")
}

fn shelf_name(song: &str) -> String {
    format!("{song}.ogg")
}

fn picture_key(id: &str, big: bool) -> String {
    format!("{}-{id}", if big { "b" } else { "c" })
}

fn millis(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

fn trouble(error: TaskError) -> &'static str {
    match error {
        TaskError::Offline => "The Kobo isn't connected to Wi-Fi.",
        TaskError::Unauthorized => {
            "Jellyfin didn't accept this Kobo's sign-in. Run sign-in.sh on your computer again."
        }
        TaskError::NotFound => "Jellyfin doesn't have this any more.",
        _ => "Jellyfin didn't answer. Check that the server is on.",
    }
}

fn song_line(song: &Song) -> String {
    if song.artist.is_empty() {
        clock(song.ms)
    } else {
        format!("{} \u{b7} {}", song.artist, clock(song.ms))
    }
}

/// Numbers good enough to shuffle a playlist with.
fn shuffle(songs: &mut [Song]) {
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |now| now.as_secs() ^ u64::from(now.subsec_nanos()) << 20)
        | 1;
    for last in (1..songs.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bound = u64::try_from(last).unwrap_or(0) + 1;
        songs.swap(last, usize::try_from(state % bound).unwrap_or(0));
    }
}

fn read<T>(bytes: Result<Vec<u8>, TaskError>, parse: impl FnOnce(&[u8]) -> Option<T>) -> Loaded<T> {
    match bytes.map(|bytes| parse(&bytes)) {
        Ok(Some(value)) => Loaded::Here(value),
        Ok(None) => Loaded::Failed(TaskError::Unreachable),
        Err(error) => Loaded::Failed(error),
    }
}

impl Aurelia {
    fn place(&self) -> &Place {
        &self.places[self.places.len() - 1].0
    }

    fn page(&self) -> usize {
        self.places[self.places.len() - 1].1
    }

    fn set_page(&mut self, page: usize) {
        let last = self.places.len() - 1;
        self.places[last].1 = page;
    }

    fn open(&mut self, context: &mut Context, place: Place) {
        self.menu = None;
        if *self.place() != place {
            self.places.retain(|(open, _)| *open != place);
            self.places.push((place, 0));
        }
        self.load_place(context);
        self.show(context);
    }

    fn song(&self) -> Option<&Song> {
        self.queue.get(self.at)
    }

    fn playing(&self) -> bool {
        self.player.as_ref().is_some_and(AudioPlayer::is_playing)
    }

    fn position(&self) -> u32 {
        self.player
            .as_ref()
            .map_or(0, |player| millis(player.position()))
    }

    // ---- Asking Jellyfin ----

    fn want(&mut self, context: &mut Context, want: Want) {
        let asked = self.wants.contains(&want) || self.fetching.iter().any(|(_, w)| *w == want);
        if !asked {
            // What the owner is waiting for goes before what they are not.
            match &want {
                Want::Cover { .. } | Want::Report { .. } => self.wants.push_back(want),
                Want::Audio { song, .. } if Some(&song.id) != self.song().map(|now| &now.id) => {
                    self.wants.push_back(want);
                }
                _ => self.wants.push_front(want),
            }
        }
        self.pump(context);
    }

    fn pump(&mut self, context: &mut Context) {
        let Some(account) = self.account.clone().filter(|_| !self.suspended) else {
            return;
        };
        while self.fetching.len() < MAX_FETCHES {
            let Some(want) = self.wants.pop_front() else {
                return;
            };
            let task = match &want {
                Want::Albums => Some(account.albums()),
                Want::Artists => Some(account.artists()),
                Want::Playlists => Some(account.playlists()),
                Want::AlbumsBy(artist) => Some(account.albums_by(artist)),
                Want::Songs(List::Album(id)) => Some(account.album(id)),
                Want::Songs(List::Playlist(id)) => Some(account.playlist(id)),
                Want::Songs(List::Liked) => Some(account.liked()),
                Want::Search(words) => Some(account.search(words)),
                Want::Cover { id, big } => {
                    let key = picture_key(id, *big);
                    if self.visible.contains(&key) {
                        Some(account.cover(id, if *big { BIG_COVER } else { tile_side(context) }))
                    } else {
                        self.pending.remove(&key);
                        None
                    }
                }
                Want::Lyrics(song) => Some(account.lyrics(song)),
                Want::Audio { song, tries } => {
                    let task = account.song(song, *tries);
                    if task.is_none() && self.song().is_some_and(|now| now.id == song.id) {
                        self.starting = false;
                        self.notice = Some("This one is too long to play on the Kobo.".to_owned());
                    }
                    task
                }
                Want::Like { song, liked } => Some(account.like(song, *liked)),
                Want::Report {
                    moment,
                    song,
                    ms,
                    paused,
                } => Some(account.report(*moment, song, *ms, *paused)),
            };
            let Some(task) = task else {
                continue;
            };
            let Some(id) = context.spawn_retrying(task) else {
                self.wants.push_front(want);
                return;
            };
            self.fetching.push((id, want));
        }
    }

    /// Asks for whatever the open place shows and does not have.
    fn load_place(&mut self, context: &mut Context) {
        match self.place().clone() {
            Place::Tab(0) if !matches!(self.albums, Loaded::Here(_)) => {
                self.want(context, Want::Albums);
            }
            Place::Tab(1) if !matches!(self.artists, Loaded::Here(_)) => {
                self.want(context, Want::Artists);
            }
            Place::Tab(2) if !matches!(self.playlists, Loaded::Here(_)) => {
                self.want(context, Want::Playlists);
            }
            Place::Artist { id, .. } => {
                if self.albums_by.0 != id || !matches!(self.albums_by.1, Loaded::Here(_)) {
                    self.albums_by = (id.clone(), Loaded::Not);
                    self.want(context, Want::AlbumsBy(id));
                }
            }
            Place::Songs { list, .. } => {
                if self.songs.0.as_ref() != Some(&list) || !matches!(self.songs.1, Loaded::Here(_))
                {
                    self.songs = (Some(list.clone()), Loaded::Not);
                    self.want(context, Want::Songs(list));
                }
            }
            Place::Lyrics => self.load_lyrics(context),
            _ => {}
        }
    }

    fn load_lyrics(&mut self, context: &mut Context) {
        let Some(song) = self.song().cloned() else {
            return;
        };
        if self.lyrics.0 == song.id && !matches!(self.lyrics.1, Loaded::Failed(_)) {
            return;
        }
        self.lyric_pages.clear();
        self.lit = None;
        self.following = true;
        if song.lyrics {
            self.lyrics = (song.id.clone(), Loaded::Not);
            self.want(context, Want::Lyrics(song.id));
        } else {
            self.lyrics = (song.id, Loaded::Here(Vec::new()));
        }
    }

    // ---- Pictures ----

    fn want_cover(&mut self, context: &mut Context, id: &str, big: bool) {
        let key = picture_key(id, big);
        self.visible.insert(key.clone());
        if !self.pictures.contains_key(&key)
            && !self.missing.contains(&key)
            && self.pending.insert(key.clone())
        {
            context.store().load_cached(key);
        }
    }

    /// Draws a cover's bytes. False when they are not a picture.
    fn took_cover(&mut self, context: &mut Context, key: &str, bytes: &[u8]) -> bool {
        self.pending.remove(key);
        let side = if key.starts_with("b-") {
            BIG_COVER
        } else {
            tile_side(context)
        };
        let Some(mut picture) = kobo_image::decode_for_panel(bytes, false)
            .and_then(|picture| picture.cover(side, side))
            .ok()
        else {
            return false;
        };
        picture.dither(kobo_image::PANEL_GREYS);
        let handle = PictureHandle(self.next_picture);
        let (width, height) = (picture.width(), picture.height());
        let Some(picture) = context.put_picture(handle, width, height, picture.into_grey()) else {
            return false;
        };
        self.next_picture = self.next_picture.wrapping_add(1).max(1);
        self.pictures.insert(key.to_owned(), picture);
        self.picture_order.push_back(key.to_owned());
        while self.picture_order.len() > KEPT_PICTURES {
            let Some(index) = self
                .picture_order
                .iter()
                .position(|old| !self.visible.contains(old))
            else {
                break;
            };
            if let Some(old) = self.picture_order.remove(index) {
                if let Some(gone) = self.pictures.remove(&old) {
                    context.drop_picture(gone.handle);
                }
            }
        }
        true
    }

    /// Redraws for a cover that arrived: when they are all here, and a few at
    /// a time before that, because every drawing is a flicker.
    fn show_cover(&mut self, context: &mut Context, key: &str) {
        if !self.visible.contains(key) {
            return;
        }
        let waiting = self
            .visible
            .iter()
            .filter(|key| self.pending.contains(*key));
        if waiting.count() % 4 == 0 {
            self.show(context);
        }
    }

    // ---- Playing ----

    fn play_songs(&mut self, context: &mut Context, songs: Vec<Song>, at: usize) {
        if songs.is_empty() {
            return;
        }
        self.stop_song(context);
        self.queue = songs;
        self.places.retain(|(place, _)| {
            !matches!(
                place,
                Place::Now | Place::Lyrics | Place::Queue | Place::Outputs
            )
        });
        self.places.push((Place::Now, 0));
        self.play_at(context, at);
    }

    /// Tells Jellyfin the song is over, before another takes its place.
    fn stop_song(&mut self, context: &mut Context) {
        if let (Some(player), Some(song)) = (&self.player, self.song()) {
            let ms = millis(player.position());
            let song = song.id.clone();
            if player.is_playing() {
                context.device().pause_audio();
            }
            self.want(
                context,
                Want::Report {
                    moment: Moment::Stopped,
                    song,
                    ms,
                    paused: false,
                },
            );
        }
        self.player = None;
    }

    fn play_at(&mut self, context: &mut Context, at: usize) {
        self.stop_song(context);
        self.at = at.min(self.queue.len().saturating_sub(1));
        self.notice = None;
        self.starting = true;
        self.lit = None;
        let Some(song) = self.song().cloned() else {
            return;
        };
        // A song that was only wanted a moment ago is in the way of this one.
        self.wants
            .retain(|want| !matches!(want, Want::Audio { song: old, .. } if old.id != song.id));
        for (task, want) in &self.fetching {
            if matches!(want, Want::Audio { song: old, .. } if old.id != song.id) {
                context.cancel(*task);
            }
        }
        if *self.place() == Place::Lyrics {
            self.set_page(0);
            self.load_lyrics(context);
        }
        if self.kept.contains(&song.id) {
            self.start_song(context);
        } else if !self.uploads.iter().any(|(id, _)| *id == song.id) {
            self.want(context, Want::Audio { song, tries: 0 });
        }
        self.start_ticking(context);
        self.show(context);
    }

    /// Plays the current song, which is on the shelf.
    fn start_song(&mut self, context: &mut Context) {
        let Some(song) = self.song().cloned() else {
            return;
        };
        self.starting = false;
        // The last played is the last to be let go of.
        self.kept.retain(|id| *id != song.id);
        self.kept.push_back(song.id.clone());
        self.queued = None;
        self.last_ms = 0;
        self.seeking = false;
        let mut player = AudioPlayer::shelf(shelf_name(&song.id), song.name.clone())
            .metadata(AudioMetadata::new(song.name).author(song.artist))
            .keep_title()
            .owns_back(true);
        player.start(context);
        player.play(context);
        self.player = Some(player);
        self.start_ticking(context);
    }

    fn step(&mut self, context: &mut Context, forward: bool) {
        if forward {
            if self.at + 1 < self.queue.len() {
                self.play_at(context, self.at + 1);
            }
        } else if self.position() > RESTART_MS || self.at == 0 {
            self.seeking = self.player.is_some();
            context.device().seek_audio(Duration::ZERO);
        } else {
            self.play_at(context, self.at - 1);
        }
    }

    fn play_or_pause(&mut self, context: &mut Context) {
        self.notice = None;
        let output = self.output;
        let Some(player) = &mut self.player else {
            if !self.queue.is_empty() && !self.starting {
                self.play_at(context, self.at);
            }
            return;
        };
        match player.playback() {
            AudioPlaybackState::Playing => context.device().pause_audio(),
            // Asked for here rather than through the player, which goes back
            // a little when a book has been paused for a while.
            AudioPlaybackState::Paused if output => context.device().play_audio(),
            _ => {
                player.play(context);
                if !output {
                    self.open(context, Place::Outputs);
                }
            }
        }
    }

    /// Fetches the song after this one while this one plays.
    fn fetch_next(&mut self, context: &mut Context) {
        let Some(next) = self.queue.get(self.at + 1).cloned() else {
            return;
        };
        let coming = self.kept.contains(&next.id)
            || self.uploads.iter().any(|(id, _)| *id == next.id)
            || self
                .fetching
                .iter()
                .map(|(_, want)| want)
                .chain(&self.wants)
                .any(|want| matches!(want, Want::Audio { song, .. } if song.id == next.id));
        if !coming {
            self.want(
                context,
                Want::Audio {
                    song: next,
                    tries: 0,
                },
            );
        }
    }

    /// Hands the runtime the next song, once it is on the shelf, so that one
    /// runs into the other without a gap.
    fn queue_next(&mut self, context: &mut Context) {
        let loaded = self.player.as_ref().is_some_and(|player| {
            matches!(
                player.playback(),
                AudioPlaybackState::Playing | AudioPlaybackState::Paused
            )
        });
        if !loaded {
            return;
        }
        let next = self
            .queue
            .get(self.at + 1)
            .map(|song| song.id.clone())
            .filter(|id| self.kept.contains(id));
        if next != self.queued {
            context
                .device()
                .queue_shelf_audio(next.as_deref().map(shelf_name));
            self.queued = next;
        }
    }

    /// The runtime went on to the next song by itself.
    fn advanced(&mut self, context: &mut Context) {
        let Some(id) = self.queued.take() else {
            return;
        };
        if let Some(old) = self.song() {
            let (song, ms) = (old.id.clone(), old.ms);
            self.want(
                context,
                Want::Report {
                    moment: Moment::Stopped,
                    song,
                    ms,
                    paused: false,
                },
            );
        }
        self.at += 1;
        self.lit = None;
        self.kept.retain(|kept| *kept != id);
        self.kept.push_back(id);
        self.report(context, Moment::Started);
        if *self.place() == Place::Lyrics {
            self.set_page(0);
            self.load_lyrics(context);
        }
        self.fetch_next(context);
        self.queue_next(context);
        self.show(context);
    }

    fn took_song(&mut self, context: &mut Context, song: &Song, bytes: Vec<u8>) {
        self.uploads.push_back((
            song.id.clone(),
            ShelfUpload::new(shelf_name(&song.id), bytes),
        ));
        if self.uploads.len() == 1 {
            self.uploads[0].1.start(context);
        }
    }

    fn uploaded(&mut self, context: &mut Context, whole: bool) {
        let Some((id, _)) = self.uploads.pop_front() else {
            return;
        };
        if whole {
            self.kept.retain(|kept| *kept != id);
            self.kept.push_back(id.clone());
            while self.kept.len() > KEPT_SONGS {
                if let Some(old) = self.kept.pop_front() {
                    context.shelf().remove(shelf_name(&old));
                }
            }
        }
        if let Some((_, next)) = self.uploads.front_mut() {
            next.start(context);
        }
        self.queue_next(context);
        if self.starting && self.song().is_some_and(|song| song.id == id) {
            if whole {
                self.start_song(context);
            } else {
                self.starting = false;
                self.notice = Some("There isn't room on the Kobo for this song.".to_owned());
            }
            self.show(context);
        }
    }

    fn toggle_like(&mut self, context: &mut Context) {
        let at = self.at;
        let Some(song) = self.queue.get_mut(at) else {
            return;
        };
        song.liked = !song.liked;
        let (id, liked) = (song.id.clone(), song.liked);
        if let Loaded::Here(songs) = &mut self.songs.1 {
            for song in songs.iter_mut().filter(|song| song.id == id) {
                song.liked = liked;
            }
        }
        if self.songs.0 == Some(List::Liked) {
            self.songs = (None, Loaded::Not);
        }
        self.want(context, Want::Like { song: id, liked });
        self.show(context);
    }

    /// Takes the volume down once it has been left alone, or looks again when
    /// it will have been.
    fn volume_fades(&mut self, context: &mut Context) {
        let Some(changed) = self.volume_shown else {
            return;
        };
        let left = VOLUME_SHOWN.saturating_sub(changed.elapsed());
        if left.is_zero() {
            self.volume_shown = None;
            if *self.place() == Place::Now {
                self.show(context);
            }
        } else if self.volume_nap.is_none() && !self.suspended {
            let seconds = u32::try_from(left.as_millis().div_ceil(1000)).unwrap_or(1);
            self.volume_nap = context.spawn(Task::Sleep { seconds });
        }
    }

    // ---- The clock ----

    fn start_ticking(&mut self, context: &mut Context) {
        self.quiet = 0;
        self.schedule_tick(context);
    }

    fn schedule_tick(&mut self, context: &mut Context) {
        if self.tick.is_none() && self.player.is_some() && !self.suspended {
            self.tick = context.spawn(Task::Sleep { seconds: 1 });
        }
    }

    /// Ticks in the background too: the next song starts from here.
    fn ticked(&mut self, context: &mut Context) {
        self.tick = None;
        if self.suspended {
            return;
        }
        // Its own nap may have found no room among the tasks.
        self.volume_fades(context);
        if self.player.is_none() {
            return;
        }
        context.device().read_audio();
        if self.playing() {
            self.quiet = 0;
            self.ticks = self.ticks.wrapping_add(1);
            if self.front && *self.place() == Place::Lyrics && self.ticks % AWAKE_SECONDS == 0 {
                context.device().keep_awake(AWAKE);
            }
            if self.ticks % REPORT_SECONDS == 0 {
                self.report(context, Moment::Progress);
            }
        } else {
            self.quiet += 1;
        }
        if self.quiet < QUIET_TICKS {
            self.schedule_tick(context);
        }
    }

    fn report(&mut self, context: &mut Context, moment: Moment) {
        if let Some(song) = self.song() {
            let want = Want::Report {
                moment,
                song: song.id.clone(),
                ms: self.position(),
                paused: !self.playing(),
            };
            self.want(context, want);
        }
    }

    // ---- Lyrics ----

    /// Lays the lyrics out in pages of whole lines.
    fn lay_out_lyrics(&mut self, context: &Context) {
        let Loaded::Here(lines) = &self.lyrics.1 else {
            return;
        };
        let paragraphs: Vec<_> = lines
            .iter()
            .enumerate()
            .map(|(index, line)| {
                let index = u32::try_from(index).unwrap_or(0);
                (index, 0, QuoteRole::Body, line.text.as_str())
            })
            .collect();
        let metrics = context.metrics();
        let pages = kobo_ui::with_text_scale(metrics.text_scale, || {
            kobo_ui::with_reading_scale(TextScale::Large, || {
                let mut area = metrics.book_page_area(true);
                area.height -= metrics.page_position_band() + area.gap;
                kobo_ui::paginate_tagged(&paragraphs, &metrics, area)
            })
        });
        // A line cut in two by the end of a page goes whole on the next one.
        let mut taken = 0;
        self.lyric_pages = pages
            .into_iter()
            .map(|page| {
                let from = taken;
                for (tag, _, _, text) in page {
                    let index = usize::try_from(tag).unwrap_or(0);
                    if lines
                        .get(index)
                        .is_some_and(|line| line.text.trim_end().ends_with(text.trim_end()))
                    {
                        taken = taken.max(index + 1);
                    }
                }
                (from..taken).collect::<Vec<_>>()
            })
            .filter(|page| !page.is_empty())
            .collect();
    }

    /// Lights the line being sung. True when the panel should change.
    fn follow(&mut self) -> bool {
        let at = self.position().saturating_add(LEAD_MS);
        let Loaded::Here(lines) = &self.lyrics.1 else {
            return false;
        };
        if self.song().map(|song| &song.id) != Some(&self.lyrics.0) {
            return false;
        }
        let lit = lines
            .iter()
            .rposition(|line| line.ms.is_some_and(|start| start <= at));
        let before = (self.lit, self.page());
        self.lit = lit;
        if let Some(lit) = lit.filter(|_| *self.place() == Place::Lyrics) {
            let page = self.lyric_pages.iter().position(|page| page.contains(&lit));
            if let Some(page) = page {
                self.following |= page == self.page();
                if self.following {
                    self.set_page(page);
                }
            }
        }
        before != (self.lit, self.page())
    }

    // ---- Screens ----

    fn show(&mut self, context: &mut Context) {
        if !self.front {
            return;
        }
        self.visible.clear();
        let screen = if self.account.is_none() {
            self.signed_out_screen()
        } else {
            match self.place().clone() {
                Place::Tab(3) => self.search_screen(context),
                Place::Tab(tab) => self.tab_screen(context, tab),
                Place::Artist { name, .. } => self.artist_screen(context, &name),
                Place::Songs { list, name } => self.songs_screen(context, &list, &name),
                Place::Now => self.now_screen(context),
                Place::Lyrics => self.lyrics_screen(context),
                Place::Queue => self.queue_screen(context),
                Place::Outputs => match &self.player {
                    Some(player) => player.screen_for(context),
                    None => self.now_screen(context),
                },
            }
        };
        context.set_screen(screen);
    }

    fn signed_out_screen(&self) -> Screen {
        let screen = ScreenBuilder::new("aurelia-account").top_bar("Aurelia");
        if self.account_read {
            screen
                .empty_state(
                    "Sign in from your computer: run apps/kobo/sign-in.sh in Aurelia's folder.",
                )
                .button(RETRY, "Try again")
                .build()
        } else {
            screen.activity("Opening Aurelia", None).build()
        }
    }

    fn now_glyph(&self, screen: ScreenBuilder) -> ScreenBuilder {
        if self.queue.is_empty() {
            screen
        } else {
            screen.top_bar_glyph(NOW, "Now playing", Glyph::Headphones)
        }
    }

    /// Something still coming, or that did not come.
    fn waiting<T>(screen: ScreenBuilder, loaded: &Loaded<T>, what: &str) -> Screen {
        match loaded {
            Loaded::Failed(error) => screen
                .error_state(trouble(*error))
                .primary_button(RETRY, "Try again")
                .build(),
            _ => screen.activity(what, None).build(),
        }
    }

    fn turns(&mut self, screen: ScreenBuilder, pages: usize) -> ScreenBuilder {
        let page = self.page().min(pages.saturating_sub(1));
        self.set_page(page);
        if pages < 2 {
            return screen;
        }
        screen.page_turns(PREVIOUS_PAGE, NEXT_PAGE).page_position(
            u16::try_from(page + 1).unwrap_or(u16::MAX),
            u16::try_from(pages).unwrap_or(u16::MAX),
        )
    }

    /// Albums in the order the owner chose. They are kept newest first.
    fn sorted_albums(&self) -> Option<Vec<Entry>> {
        let Loaded::Here(albums) = &self.albums else {
            return None;
        };
        let mut albums = albums.clone();
        if self.by_name {
            albums.sort_by_cached_key(|album| album.name.to_lowercase());
        }
        Some(albums)
    }

    fn covers(
        &mut self,
        context: &mut Context,
        screen: ScreenBuilder,
        entries: &[Entry],
        glyph: Glyph,
        nav_bar: bool,
    ) -> ScreenBuilder {
        let pages = context.paginate_tiles(entries.len(), TileShape::Square, nav_bar);
        let screen = self.turns(screen, pages.len());
        let showing = pages.get(self.page()).cloned().unwrap_or_default();
        for index in &showing {
            if entries[*index].cover {
                self.want_cover(context, &entries[*index].id, false);
            }
        }
        screen.picture_tiles(
            TileShape::Square,
            showing.into_iter().map(|index| {
                let entry = &entries[index];
                let picture = self.pictures.get(&picture_key(&entry.id, false)).copied();
                (row(index), entry.name.clone(), glyph, picture)
            }),
        )
    }

    fn tab_screen(&mut self, context: &mut Context, tab: usize) -> Screen {
        let bar = |screen: ScreenBuilder| screen.nav_bar_marked(tab, TABS);
        let mut screen = ScreenBuilder::new(format!("aurelia-{tab}")).top_bar(if tab == 0 {
            if self.by_name {
                "Albums A\u{2013}Z"
            } else {
                "Newest albums"
            }
        } else {
            TABS[tab].1
        });
        screen = self.now_glyph(screen);
        if tab == 0 {
            let Some(albums) = self.sorted_albums() else {
                return Self::waiting(bar(screen), &self.albums, "Getting your albums");
            };
            screen = screen.top_bar_glyph(
                SORT,
                if self.by_name {
                    "Newest first"
                } else {
                    "A to Z"
                },
                Glyph::Filter,
            );
            if albums.is_empty() {
                return bar(screen.empty_state("There are no albums on this server.")).build();
            }
            screen = self.covers(context, screen, &albums, Glyph::Headphones, true);
            return bar(screen).build();
        }
        let loaded = if tab == 1 {
            &self.artists
        } else {
            &self.playlists
        };
        let Loaded::Here(entries) = loaded else {
            return Self::waiting(bar(screen), loaded, "Asking Jellyfin");
        };
        if tab == 1 {
            let artists = entries.clone();
            screen = self.covers(context, screen, &artists, Glyph::Person, true);
            return bar(screen).build();
        }
        let mut rows: Vec<(String, String)> = entries
            .iter()
            .map(|entry| (entry.name.clone(), entry.detail.clone()))
            .collect();
        rows.insert(0, ("Liked songs".to_owned(), String::new()));
        let measured: Vec<_> = rows
            .iter()
            .map(|(name, detail)| (name.as_str(), detail.as_str()))
            .collect();
        let pages = context.paginate_rows(&measured, true);
        screen = self.turns(screen, pages.len());
        let showing = pages.get(self.page()).cloned().unwrap_or_default();
        screen = screen.rows(showing.into_iter().map(|index| {
            let glyph = if index == 0 {
                Glyph::Heart
            } else {
                Glyph::Headphones
            };
            let (name, detail) = rows[index].clone();
            (row(index), name, detail, glyph)
        }));
        bar(screen).build()
    }

    fn artist_screen(&mut self, context: &mut Context, name: &str) -> Screen {
        let screen = ScreenBuilder::new("aurelia-artist")
            .top_bar(name)
            .owns_back(true);
        let screen = self.now_glyph(screen);
        let Loaded::Here(albums) = &self.albums_by.1 else {
            return Self::waiting(screen, &self.albums_by.1, "Getting their albums");
        };
        if albums.is_empty() {
            return screen.empty_state("No albums of their own.").build();
        }
        let albums = albums.clone();
        self.covers(context, screen, &albums, Glyph::Headphones, false)
            .build()
    }

    fn songs_screen(&mut self, context: &mut Context, list: &List, name: &str) -> Screen {
        let screen = ScreenBuilder::new("aurelia-songs")
            .top_bar(name)
            .owns_back(true);
        let screen = self.now_glyph(screen);
        let Loaded::Here(songs) = &self.songs.1 else {
            return Self::waiting(screen, &self.songs.1, "Getting the songs");
        };
        if songs.is_empty() {
            return screen
                .empty_state(if *list == List::Liked {
                    "Songs you like show up here."
                } else {
                    "There are no songs here."
                })
                .build();
        }
        let top =
            |screen: ScreenBuilder| screen.choices([(PLAY_ALL, "Play"), (SHUFFLE, "Shuffle")]);
        let songs = songs.clone();
        self.song_rows(context, screen, &songs, top)
    }

    fn song_rows(
        &mut self,
        context: &mut Context,
        screen: ScreenBuilder,
        songs: &[Song],
        top: impl Fn(ScreenBuilder) -> ScreenBuilder,
    ) -> Screen {
        let lines: Vec<(String, String)> = songs
            .iter()
            .map(|song| (song.name.clone(), song_line(song)))
            .collect();
        let measured: Vec<_> = lines
            .iter()
            .map(|(name, line)| (name.as_str(), line.as_str()))
            .collect();
        let placed = top(ScreenBuilder::new("aurelia-measure").top_bar("")).build();
        let pages =
            context.paginate_rows_with_menu_under(&measured, false, Position::AtTheFoot, &placed);
        let screen = top(self.turns(screen, pages.len()));
        let showing = pages.get(self.page()).cloned().unwrap_or_default();
        let now = self.song().map(|song| song.id.clone());
        let menu = self.menu.filter(|open| showing.contains(open));
        let screen = screen.rows_with_menu(showing.into_iter().map(|index| {
            let lead = if now.as_ref() == Some(&songs[index].id) {
                RowLead::Icon(Glyph::Headphones)
            } else {
                RowLead::Number(u16::try_from(index + 1).unwrap_or(u16::MAX))
            };
            let (name, line) = lines[index].clone();
            (row(index), name, line, lead, row_menu(index))
        }));
        match menu {
            Some(index) => screen
                .row_overflow(
                    row_menu(index),
                    true,
                    [
                        (PLAY_NEXT, "Play next", Glyph::Next),
                        (PLAY_LAST, "Add to the queue", Glyph::Plus),
                    ],
                )
                .build(),
            None => screen.build(),
        }
    }

    fn search_screen(&mut self, context: &mut Context) -> Screen {
        let screen = ScreenBuilder::new("aurelia-search").top_bar("Search");
        if self.typing.is_open() {
            return screen
                .text_entry(&self.typing, "Search your music", "Search")
                .build();
        }
        let screen = self.now_glyph(screen).nav_bar_marked(3, TABS);
        let top = |screen: ScreenBuilder, searched: &str| {
            screen.field(SEARCH, searched, "Songs, albums and artists")
        };
        let searched = self.searched.clone();
        if searched.is_empty() {
            return top(screen, "").build();
        }
        let Loaded::Here(found) = &self.found else {
            return Self::waiting(top(screen, &searched), &self.found, "Searching");
        };
        if found.is_empty() {
            return top(screen, &searched)
                .secondary("Nothing matches that.")
                .build();
        }
        let rows: Vec<(String, String, Glyph)> = found
            .iter()
            .map(|one| match one {
                Found::Artist(artist) => (artist.name.clone(), "Artist".to_owned(), Glyph::Person),
                Found::Album(album) => (
                    album.name.clone(),
                    format!("Album \u{b7} {}", album.detail),
                    Glyph::Folder,
                ),
                Found::Song(song) => (song.name.clone(), song_line(song), Glyph::Headphones),
            })
            .collect();
        let measured: Vec<_> = rows
            .iter()
            .map(|(name, line, _)| (name.as_str(), line.as_str()))
            .collect();
        let placed = top(ScreenBuilder::new("aurelia-measure").top_bar(""), &searched).build();
        let pages = context.paginate_rows_under(&measured, true, Position::AtTheFoot, &placed);
        let screen = top(self.turns(screen, pages.len()), &searched);
        let showing = pages.get(self.page()).cloned().unwrap_or_default();
        screen
            .rows(showing.into_iter().map(|index| {
                let (name, line, glyph) = rows[index].clone();
                (row(index), name, line, glyph)
            }))
            .build()
    }

    fn now_screen(&mut self, context: &mut Context) -> Screen {
        let Some(song) = self.song().cloned() else {
            return ScreenBuilder::new("aurelia-now")
                .top_bar("Now playing")
                .owns_back(true)
                .empty_state("Nothing is playing.")
                .build();
        };
        let cover = song.cover.as_ref().and_then(|id| {
            self.want_cover(context, id, true);
            self.pictures.get(&picture_key(id, true)).copied()
        });
        let position = self.position();
        let (label, glyph) = if self.playing() {
            ("Pause", Glyph::Pause)
        } else {
            ("Play", Glyph::Play)
        };
        let loading = self.starting
            || self
                .player
                .as_ref()
                .is_some_and(|player| player.playback() == AudioPlaybackState::Loading);
        let mut screen = ScreenBuilder::new("aurelia-now")
            .top_bar("Now playing")
            .top_bar_glyph(OUTPUT, "Headphones and speakers", Glyph::Bluetooth)
            .owns_back(true);
        if let Some(notice) = &self.notice {
            screen = screen.banner(BannerLevel::Attention, notice.clone());
        } else if let Some(cover) = cover {
            screen = screen.unframed_picture(cover, COVER_MM);
        }
        let from = if song.album.is_empty() || song.album == song.name {
            song.artist.clone()
        } else {
            format!("{} \u{b7} {}", song.artist, song.album)
        };
        let percent = u64::from(position) * 100 / u64::from(song.ms.max(1));
        screen = screen
            .heading(song.name.clone())
            .secondary(from)
            .progress(u8::try_from(percent.min(100)).unwrap_or(100))
            .section_with_value(
                format!("{} of {}", self.at + 1, self.queue.len()),
                if loading {
                    "Getting the song\u{2026}".to_owned()
                } else {
                    format!("{} of {}", clock(position), clock(song.ms))
                },
            )
            .controls(
                5,
                [
                    (QUIETER, "Quieter", Glyph::VolumeDown),
                    (PREVIOUS, "Previous song", Glyph::Previous),
                    (PLAY, label, glyph),
                    (NEXT, "Next song", Glyph::Next),
                    (LOUDER, "Louder", Glyph::VolumeUp),
                ],
            )
            .choices([
                (LYRICS, "Lyrics"),
                (QUEUE, "Up next"),
                (LIKE, if song.liked { "Liked" } else { "Like" }),
            ]);
        if self.volume_shown.is_some() {
            screen = screen.notice(PLAY, format!("Volume {}%", self.volume), |notice| {
                notice.progress(self.volume)
            });
        }
        screen.build()
    }

    fn lyrics_screen(&mut self, context: &mut Context) -> Screen {
        let title = self
            .song()
            .map_or("Lyrics".to_owned(), |song| song.name.clone());
        let (label, glyph) = if self.playing() {
            ("Pause", Glyph::Pause)
        } else {
            ("Play", Glyph::Play)
        };
        let screen = ScreenBuilder::new("aurelia-lyrics")
            .top_bar(title)
            .top_bar_glyph(NEXT, "Next song", Glyph::Next)
            .top_bar_glyph(PLAY, label, glyph)
            .owns_back(true);
        let Loaded::Here(lines) = &self.lyrics.1 else {
            return Self::waiting(screen, &self.lyrics.1, "Getting the lyrics");
        };
        if lines.is_empty() {
            return screen.empty_state("This song has no lyrics.").build();
        }
        if self.lyric_pages.is_empty() {
            self.lay_out_lyrics(context);
            self.follow();
        }
        let Loaded::Here(lines) = &self.lyrics.1 else {
            return screen.build();
        };
        let lines = lines.clone();
        let mut screen = self.turns(
            screen.reading(true).text_scale(TextScale::Large),
            self.lyric_pages.len(),
        );
        for index in self.lyric_pages.get(self.page()).into_iter().flatten() {
            let text = lines[*index].text.clone();
            let spans = (self.lit == Some(*index))
                .then(|| RichTextSpan {
                    start: 0,
                    end: text.len(),
                    presentation: TextPresentation {
                        highlighted: true,
                        ..TextPresentation::default()
                    },
                })
                .into_iter()
                .collect::<Vec<_>>();
            screen = screen.rich_text(text, spans, ParagraphPresentation::PLAIN);
        }
        screen.build()
    }

    fn queue_screen(&mut self, context: &mut Context) -> Screen {
        let screen = ScreenBuilder::new("aurelia-queue")
            .top_bar("Up next")
            .owns_back(true);
        let rows: Vec<(String, String)> = self.queue[self.at..]
            .iter()
            .map(|song| (song.name.clone(), song_line(song)))
            .collect();
        let measured: Vec<_> = rows
            .iter()
            .map(|(name, line)| (name.as_str(), line.as_str()))
            .collect();
        let pages = context.paginate_rows(&measured, false);
        let screen = self.turns(screen, pages.len());
        let showing = pages.get(self.page()).cloned().unwrap_or_default();
        screen
            .rows(showing.into_iter().map(|index| {
                let lead = if index == 0 {
                    RowLead::Icon(Glyph::Headphones)
                } else {
                    RowLead::Number(u16::try_from(index).unwrap_or(u16::MAX))
                };
                let (name, line) = rows[index].clone();
                (row(self.at + index), name, line, lead)
            }))
            .build()
    }

    // ---- Taps ----

    fn pressed(&mut self, context: &mut Context, action: ActionId) {
        let index = |name: fn(usize) -> String, count: usize| {
            (0..count).find(|index| action == action_id(&name(*index)))
        };
        if let Some(tab) = TABS.iter().position(|(name, ..)| action == action_id(name)) {
            self.places = vec![(Place::Tab(tab), 0)];
            self.load_place(context);
            if tab == 3 && self.searched.is_empty() {
                self.typing.open();
            }
            self.show(context);
            return;
        }
        match self.place().clone() {
            Place::Tab(0) => {
                let albums = self.sorted_albums().unwrap_or_default();
                if let Some(album) = index(row, albums.len()).map(|index| &albums[index]) {
                    self.open_album(context, album);
                }
            }
            Place::Tab(1) => {
                if let Loaded::Here(artists) = &self.artists {
                    if let Some(index) = index(row, artists.len()) {
                        let artist = artists[index].clone();
                        self.open_artist(context, artist);
                    }
                }
            }
            Place::Tab(2) => {
                if let Loaded::Here(playlists) = &self.playlists {
                    let place = match index(row, playlists.len() + 1) {
                        Some(0) => Place::Songs {
                            list: List::Liked,
                            name: "Liked songs".to_owned(),
                        },
                        Some(index) => Place::Songs {
                            list: List::Playlist(playlists[index - 1].id.clone()),
                            name: playlists[index - 1].name.clone(),
                        },
                        None => return,
                    };
                    self.open(context, place);
                }
            }
            Place::Tab(_) => {
                if let Loaded::Here(found) = &self.found {
                    match index(row, found.len()).map(|index| found[index].clone()) {
                        Some(Found::Artist(artist)) => self.open_artist(context, artist),
                        Some(Found::Album(album)) => self.open_album(context, &album),
                        Some(Found::Song(song)) => self.play_songs(context, vec![song], 0),
                        None => {}
                    }
                }
            }
            Place::Artist { .. } => {
                if let Loaded::Here(albums) = &self.albums_by.1 {
                    if let Some(index) = index(row, albums.len()) {
                        let album = albums[index].clone();
                        self.open_album(context, &album);
                    }
                }
            }
            Place::Songs { .. } => {
                let Loaded::Here(songs) = &self.songs.1 else {
                    return;
                };
                let mut songs = songs.clone();
                if action == action_id(PLAY_ALL) {
                    self.play_songs(context, songs, 0);
                } else if action == action_id(SHUFFLE) {
                    shuffle(&mut songs);
                    self.play_songs(context, songs, 0);
                } else if let Some(index) = index(row, songs.len()) {
                    self.play_songs(context, songs, index);
                } else if let Some(index) = index(row_menu, songs.len()) {
                    self.menu = Some(index);
                    self.show(context);
                } else if let Some(song) = self.menu.take().and_then(|menu| songs.get(menu)) {
                    if action == action_id(PLAY_NEXT) || action == action_id(PLAY_LAST) {
                        let song = song.clone();
                        self.add(context, song, action == action_id(PLAY_NEXT));
                    }
                    self.show(context);
                }
            }
            Place::Queue => {
                if let Some(at) = index(row, self.queue.len()) {
                    self.places.pop();
                    self.play_at(context, at);
                }
            }
            _ => {}
        }
    }

    fn add(&mut self, context: &mut Context, song: Song, next: bool) {
        if self.queue.is_empty() {
            self.play_songs(context, vec![song], 0);
            return;
        }
        let at = if next { self.at + 1 } else { self.queue.len() };
        self.queue.insert(at, song);
        if self.playing() {
            self.fetch_next(context);
        }
        self.queue_next(context);
    }

    fn open_album(&mut self, context: &mut Context, album: &Entry) {
        self.open(
            context,
            Place::Songs {
                list: List::Album(album.id.clone()),
                name: album.name.clone(),
            },
        );
    }

    fn open_artist(&mut self, context: &mut Context, artist: Entry) {
        self.open(
            context,
            Place::Artist {
                id: artist.id,
                name: artist.name,
            },
        );
    }

    fn turn(&mut self, context: &mut Context, forward: bool) {
        self.following = false;
        self.menu = None;
        // Drawing holds the page to the ones there are.
        let page = self.page();
        self.set_page(if forward {
            page + 1
        } else {
            page.saturating_sub(1)
        });
        self.show(context);
    }

    fn back(&mut self, context: &mut Context) {
        if self.menu.take().is_none() {
            if self.places.len() > 1 {
                self.places.pop();
                self.load_place(context);
            } else {
                context.exit();
                return;
            }
        }
        self.show(context);
    }

    // ---- Answers ----

    fn arrived(&mut self, context: &mut Context, want: Want, outcome: TaskOutcome) {
        let bytes = match outcome {
            TaskOutcome::Completed(bytes) => Ok(bytes),
            TaskOutcome::Failed(error) => Err(error),
            // What this gave up on is no longer wanted. What going to sleep
            // gave up on still is.
            TaskOutcome::Cancelled => {
                if self.suspended && !matches!(want, Want::Report { .. }) {
                    self.wants.push_front(want);
                }
                return;
            }
        };
        match want {
            Want::Albums | Want::Artists | Want::Playlists => {
                let (slot, key) = match want {
                    Want::Albums => (&mut self.albums, ALBUMS),
                    Want::Artists => (&mut self.artists, ARTISTS),
                    _ => (&mut self.playlists, PLAYLISTS),
                };
                let fresh = read(bytes, api::entries);
                // A list that could not be renewed is still a list.
                if matches!((&*slot, &fresh), (Loaded::Here(_), Loaded::Failed(_))) {
                    return;
                }
                if let (Loaded::Here(old), Loaded::Here(new)) = (&*slot, &fresh) {
                    if old == new {
                        return;
                    }
                }
                if let Loaded::Here(entries) = &fresh {
                    context.store().save(key, api::encode(entries));
                }
                *slot = fresh;
                if matches!(self.place(), Place::Tab(_)) {
                    self.show(context);
                }
            }
            Want::AlbumsBy(artist) => {
                if self.albums_by.0 == artist {
                    self.albums_by.1 = read(bytes, api::entries);
                    self.show(context);
                }
            }
            Want::Songs(list) => {
                if self.songs.0.as_ref() == Some(&list) {
                    self.songs.1 = read(bytes, api::songs);
                    self.show(context);
                }
            }
            Want::Search(words) => {
                if self.searched == words {
                    self.found = read(bytes, api::found);
                    self.show(context);
                }
            }
            Want::Cover { id, big } => {
                let key = picture_key(&id, big);
                self.pending.remove(&key);
                match bytes {
                    Ok(bytes) if self.took_cover(context, &key, &bytes) => {
                        context.store().cache(&key, bytes);
                    }
                    _ => {
                        self.missing.insert(key.clone());
                    }
                }
                self.show_cover(context, &key);
            }
            Want::Lyrics(song) => {
                if self.lyrics.0 == song {
                    self.lyrics.1 = match bytes {
                        Err(TaskError::NotFound) => Loaded::Here(Vec::new()),
                        bytes => read(bytes, api::lines),
                    };
                    if *self.place() == Place::Lyrics {
                        self.show(context);
                    }
                }
            }
            Want::Audio { song, tries } => {
                let current = self.song().is_some_and(|now| now.id == song.id);
                match bytes {
                    Ok(bytes) => self.took_song(context, &song, bytes),
                    Err(TaskError::TooLarge) if tries + 1 < MAX_TRIES => {
                        let tries = tries + 1;
                        self.want(context, Want::Audio { song, tries });
                    }
                    Err(error) if current && self.starting => {
                        self.starting = false;
                        self.notice = Some(trouble(error).to_owned());
                        self.show(context);
                    }
                    Err(_) => {}
                }
            }
            Want::Like { .. } | Want::Report { .. } => {}
        }
    }

    fn after_audio(&mut self, context: &mut Context, was: AudioPlaybackState, failed: bool) {
        let Some(player) = &self.player else {
            return;
        };
        let now = player.playback();
        let started = now == AudioPlaybackState::Playing && was != now;
        if now == AudioPlaybackState::Finished {
            if self.at + 1 < self.queue.len() {
                self.play_at(context, self.at + 1);
            } else if was != now {
                self.report(context, Moment::Stopped);
                self.show(context);
            }
            return;
        }
        if started {
            self.notice = None;
            self.report(context, Moment::Started);
            self.fetch_next(context);
            self.queue_next(context);
            self.start_ticking(context);
            if *self.place() == Place::Outputs {
                self.places.pop();
            }
        }
        let moved = self.follow();
        let clock = self.position() / CLOCK_MS;
        let clock_moved = std::mem::replace(&mut self.clock, clock) != clock;
        let draw = match self.place() {
            Place::Now => started || was != now || failed || clock_moved,
            Place::Lyrics => moved || was != now,
            Place::Outputs => was != now || failed,
            _ => started,
        };
        if draw {
            self.show(context);
        }
    }
}

/// The side of a cover in the album grid, in pixels.
fn tile_side(context: &Context) -> u32 {
    let (width, height) = context.metrics().tile_body(TileShape::Square);
    u32::try_from(width.min(height)).unwrap_or(1).max(1)
}

impl KoboApp for Aurelia {
    fn on_start(&mut self, context: &mut Context) {
        context.store().load(ACCOUNT);
        for list in [ALBUMS, ARTISTS, PLAYLISTS] {
            context.store().load(list);
        }
        context.shelf().list();
        context.device().read_bluetooth();
        context.device().read_audio();
        self.show(context);
    }

    fn on_action(&mut self, context: &mut Context, action: ActionId) {
        if self.player.is_some() {
            self.start_ticking(context);
        }
        match self.typing.handle(action) {
            Some(Typing::Submitted(words)) => {
                self.set_page(0);
                self.searched.clone_from(&words);
                self.found = Loaded::Not;
                self.want(context, Want::Search(words));
                self.show(context);
                return;
            }
            Some(_) => {
                self.show(context);
                return;
            }
            None => {}
        }
        if *self.place() == Place::Outputs {
            let Some(player) = &mut self.player else {
                self.back(context);
                return;
            };
            if action == ActionId::BACK {
                player.press(context, action);
                self.back(context);
            } else {
                player.press(context, action);
                self.show(context);
            }
            return;
        }
        if action == ActionId::BACK {
            self.back(context);
        } else if action == action_id(PREVIOUS_PAGE) {
            self.turn(context, false);
        } else if action == action_id(NEXT_PAGE) {
            self.turn(context, true);
        } else if action == action_id(NOW) {
            self.open(context, Place::Now);
        } else if action == action_id(LYRICS) {
            self.open(context, Place::Lyrics);
        } else if action == action_id(QUEUE) {
            self.open(context, Place::Queue);
        } else if action == action_id(SORT) {
            self.by_name = !self.by_name;
            self.set_page(0);
            self.show(context);
        } else if action == action_id(RETRY) {
            if self.account.is_none() {
                self.account_read = false;
                context.store().load(ACCOUNT);
            } else {
                if *self.place() == Place::Tab(3) {
                    self.found = Loaded::Not;
                    self.want(context, Want::Search(self.searched.clone()));
                }
                self.missing.clear();
                self.load_place(context);
            }
            self.show(context);
        } else if action == action_id(PLAY) {
            self.play_or_pause(context);
            self.show(context);
        } else if action == action_id(PREVIOUS) {
            self.step(context, false);
        } else if action == action_id(NEXT) {
            self.step(context, true);
        } else if action == action_id(LIKE) {
            self.toggle_like(context);
        } else if action == action_id(OUTPUT) {
            if let Some(player) = &mut self.player {
                player.press(context, action_id(PLAYER_OUTPUT));
                self.open(context, Place::Outputs);
            }
        } else if action == action_id(QUIETER) || action == action_id(LOUDER) {
            self.volume = if action == action_id(LOUDER) {
                self.volume.saturating_add(VOLUME_STEP).min(100)
            } else {
                self.volume.saturating_sub(VOLUME_STEP)
            };
            self.volume_asked += 1;
            context.device().set_audio_volume(self.volume);
            self.volume_shown = Some(Instant::now());
            self.volume_fades(context);
            self.show(context);
        } else {
            self.pressed(context, action);
        }
    }

    fn on_page_turn(&mut self, context: &mut Context, forward: bool) {
        self.turn(context, forward);
    }

    fn on_background(&mut self, _context: &mut Context) {
        self.front = false;
    }

    /// Going to sleep is not going away: the panel is this application's
    /// again when the reader wakes.
    fn on_suspend(&mut self, _context: &mut Context) {
        self.suspended = true;
    }

    fn on_resume(&mut self, context: &mut Context) {
        self.suspended = false;
        // The clocks stopped with everything else and do not report back.
        self.tick = None;
        self.volume_nap = None;
        self.volume_shown = None;
        context.device().read_bluetooth();
        context.device().read_audio();
        self.start_ticking(context);
        self.pump(context);
        self.show(context);
    }

    fn on_foreground(&mut self, context: &mut Context) {
        self.front = true;
        self.start_ticking(context);
        self.show(context);
    }

    fn on_exit(&mut self, context: &mut Context) {
        if self.player.is_some() {
            self.report(context, Moment::Stopped);
        }
    }

    fn on_task(&mut self, context: &mut Context, task: TaskId, outcome: TaskOutcome) {
        if self.volume_nap == Some(task) {
            self.volume_nap = None;
            self.volume_fades(context);
            return;
        }
        if self.tick == Some(task) {
            self.ticked(context);
            return;
        }
        if let Some(player) = &mut self.player {
            if player.on_task(context, task, &outcome) {
                return;
            }
        }
        if let Some(index) = self.fetching.iter().position(|(id, _)| *id == task) {
            let (_, want) = self.fetching.swap_remove(index);
            self.arrived(context, want, outcome);
            self.pump(context);
        }
    }

    fn on_load(&mut self, context: &mut Context, key: &str, result: StoreResult) {
        let value = match result {
            StoreResult::Loaded { value, .. } => value,
            _ => None,
        };
        let list = match key {
            ACCOUNT => {
                self.account_read = true;
                self.account = value.as_deref().and_then(Account::parse);
                if self.account.is_some() {
                    // The lists kept from last time are shown meanwhile.
                    self.want(context, Want::Playlists);
                    self.want(context, Want::Artists);
                    self.want(context, Want::Albums);
                }
                self.show(context);
                return;
            }
            ALBUMS => &mut self.albums,
            ARTISTS => &mut self.artists,
            PLAYLISTS => &mut self.playlists,
            _ => {
                let prefix = cache_key("");
                let Some(key) = key.strip_prefix(prefix.as_str()) else {
                    return;
                };
                if value.is_some_and(|bytes| self.took_cover(context, key, &bytes)) {
                    self.show_cover(context, key);
                } else if let Some((size, id)) = key.split_once('-') {
                    self.pending.insert(key.to_owned());
                    let (id, big) = (id.to_owned(), size == "b");
                    self.want(context, Want::Cover { id, big });
                }
                return;
            }
        };
        if let (Some(value), Loaded::Not) = (value, &*list) {
            *list = Loaded::Here(api::decode(&value));
            self.show(context);
        }
    }

    fn on_store(&mut self, _context: &mut Context, result: StoreResult) {
        if let StoreResult::Shelf(blobs) = result {
            let names = blobs
                .iter()
                .filter_map(|(name, _)| name.strip_suffix(".ogg"));
            self.kept = names.map(str::to_owned).collect();
        }
    }

    fn on_shelf(&mut self, context: &mut Context, name: &str, result: StoreResult) {
        let Some((_, upload)) = self.uploads.front_mut() else {
            return;
        };
        if upload.name() != name {
            return;
        }
        match upload.advance(context, &result) {
            ShelfProgress::Done => self.uploaded(context, true),
            ShelfProgress::Failed(_) => self.uploaded(context, false),
            ShelfProgress::Moving { .. } | ShelfProgress::Elsewhere => {}
        }
    }

    fn on_device_result(
        &mut self,
        context: &mut Context,
        request: DeviceRequest,
        result: DeviceResult,
    ) {
        if matches!(request, DeviceRequest::QueueAudio { .. }) {
            if matches!(result, DeviceResult::Failed(_) | DeviceResult::Denied(_)) {
                self.queued = None;
            }
            return;
        }
        if matches!(request, DeviceRequest::SetAudioVolume { .. }) {
            self.volume_asked = self.volume_asked.saturating_sub(1);
        }
        if let (0, DeviceResult::Audio { volume, .. }) = (self.volume_asked, &result) {
            self.volume = *volume;
        }
        let mut connected = false;
        if let DeviceResult::Bluetooth {
            enabled, devices, ..
        } = &result
        {
            let output = *enabled
                && devices
                    .iter()
                    .any(|device| device.connected && device.kind == BluetoothDeviceKind::Audio);
            connected = output && !self.output;
            self.output = output;
        }
        let waiting = matches!(
            self.player.as_ref().map(AudioPlayer::playback),
            Some(AudioPlaybackState::Idle)
        );
        let Some(player) = &mut self.player else {
            return;
        };
        let was = player.playback();
        if !player.on_device_result(context, &request, &result) {
            return;
        }
        let failed = matches!(result, DeviceResult::Failed(_) | DeviceResult::Denied(_));
        if matches!(result, DeviceResult::Bluetooth { .. }) {
            // A song started with nothing connected waits in the player, on
            // the list of what there is to connect.
            if waiting && !self.output && matches!(self.place(), Place::Now) {
                self.open(context, Place::Outputs);
            } else if *self.place() == Place::Outputs {
                if connected && waiting {
                    self.places.pop();
                }
                self.show(context);
            }
            return;
        }
        if *self.place() == Place::Outputs && !matches!(result, DeviceResult::Audio { .. }) {
            self.show(context);
        }
        if let (DeviceResult::Failed(error), Some(song)) = (&result, self.song()) {
            if matches!(request, DeviceRequest::LoadAudio { .. }) {
                // Fetched again the next time it is wanted.
                let id = song.id.clone();
                context.shelf().remove(shelf_name(&id));
                self.kept.retain(|kept| *kept != id);
                self.player = None;
                self.notice =
                    Some("This song couldn't be played. Tap Play to try again.".to_owned());
                self.show(context);
                return;
            }
            self.notice = Some(match error {
                DeviceError::Unreachable => {
                    "The headphones aren't answering. Check they're on, then tap Play.".to_owned()
                }
                _ => "The sound stopped. Tap Play to try again.".to_owned(),
            });
        }
        let at = self.position();
        let before = std::mem::replace(&mut self.last_ms, at);
        if matches!(request, DeviceRequest::SeekAudio { .. }) {
            self.seeking = false;
        } else if !self.seeking && self.queued.is_some() && at.saturating_add(2_000) < before {
            self.advanced(context);
        }
        self.after_audio(context, was, failed);
    }
}

fn main() -> ExitCode {
    match kobo_sdk::run(APP, Aurelia::default()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{APP}: {error}");
            ExitCode::FAILURE
        }
    }
}

//! What Aurelia asks Jellyfin for, and what it makes of the answers.

use kobo_json::Value;
use kobo_sdk::{Header, Task};

/// A song has to arrive in one answer, because a song Jellyfin converts
/// cannot be asked for in pieces. This leaves room under the runtime's 4 MiB
/// for the container and for a bitrate that runs over.
const SONG_BYTES: u64 = 3_700_000;
const MAX_BITRATE: u64 = 160_000;
const MIN_BITRATE: u64 = 24_000;
const ANSWER_BYTES: u32 = 4 * 1024 * 1024;
const COVER_BYTES: u32 = 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Account {
    server: String,
    token: String,
    user: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Song {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub album: String,
    pub ms: u32,
    pub liked: bool,
    pub lyrics: bool,
    /// The item whose picture is this song's cover.
    pub cover: Option<String>,
}

/// An album, an artist or a playlist: something with a name that opens.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub cover: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Found {
    Album(Entry),
    Artist(Entry),
    Song(Song),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Line {
    /// When it is sung, or `None` in lyrics without times.
    pub ms: Option<u32>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Moment {
    Started,
    Progress,
    Stopped,
}

impl Account {
    /// The account `sign-in.sh` writes: server, token and user, a line each.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines().map(str::trim);
        let server = lines.next()?.trim_end_matches('/').to_owned();
        let token = lines.next()?.to_owned();
        let user = lines.next()?.to_owned();
        (server.starts_with("https://") && !token.is_empty() && !user.is_empty()).then_some(Self {
            server,
            token,
            user,
        })
    }

    /// The token goes in the address: applications may not set the header
    /// Jellyfin otherwise reads it from.
    fn url(&self, path: &str, query: &str) -> String {
        format!(
            "{}{path}?ApiKey={}&userId={}{query}",
            self.server, self.token, self.user
        )
    }

    fn get(&self, path: &str, query: &str, max_bytes: u32) -> Task {
        Task::Fetch {
            url: self.url(path, query),
            offset: 0,
            max_bytes,
            credential: None,
            headers: vec![Header::new("Accept", "*/*")],
        }
    }

    fn items(&self, query: &str) -> Task {
        self.get(
            "/Items",
            &format!(
                "&Recursive=true&EnableTotalRecordCount=false&EnableImageTypes=Primary\
                 &ImageTypeLimit=1{query}"
            ),
            ANSWER_BYTES,
        )
    }

    pub fn albums(&self) -> Task {
        self.items(
            "&IncludeItemTypes=MusicAlbum&SortBy=DateCreated&SortOrder=Descending\
             &EnableUserData=false",
        )
    }

    pub fn albums_by(&self, artist: &str) -> Task {
        self.items(&format!(
            "&IncludeItemTypes=MusicAlbum&AlbumArtistIds={artist}\
             &SortBy=ProductionYear,SortName&SortOrder=Descending,Ascending&EnableUserData=false"
        ))
    }

    pub fn artists(&self) -> Task {
        self.get(
            "/Artists/AlbumArtists",
            "&SortBy=SortName&EnableTotalRecordCount=false&EnableUserData=false\
             &EnableImageTypes=Primary&ImageTypeLimit=1",
            ANSWER_BYTES,
        )
    }

    pub fn playlists(&self) -> Task {
        self.items(
            "&IncludeItemTypes=Playlist&MediaTypes=Audio&SortBy=SortName&EnableUserData=false\
             &Fields=ChildCount",
        )
    }

    pub fn album(&self, id: &str) -> Task {
        self.items(&format!(
            "&IncludeItemTypes=Audio&AlbumIds={id}&SortBy=ParentIndexNumber,IndexNumber,SortName"
        ))
    }

    pub fn playlist(&self, id: &str) -> Task {
        self.get(
            &format!("/Playlists/{id}/Items"),
            "&EnableImageTypes=Primary&ImageTypeLimit=1",
            ANSWER_BYTES,
        )
    }

    pub fn liked(&self) -> Task {
        self.items("&IncludeItemTypes=Audio&IsFavorite=true&SortBy=SortName")
    }

    pub fn search(&self, words: &str) -> Task {
        self.items(&format!(
            "&IncludeItemTypes=MusicAlbum,Audio,MusicArtist&Limit=60&searchTerm={}",
            encoded(words)
        ))
    }

    pub fn cover(&self, id: &str, side: u32) -> Task {
        self.get(
            &format!("/Items/{id}/Images/Primary"),
            &format!("&fillWidth={side}&fillHeight={side}&quality=85&format=Jpg&animated=false"),
            COVER_BYTES,
        )
    }

    pub fn lyrics(&self, song: &str) -> Task {
        self.get(&format!("/Audio/{song}/Lyrics"), "", ANSWER_BYTES)
    }

    /// The song as Opus, small enough to come whole. `None` for one too long
    /// to be worth hearing at the size it would have to be.
    pub fn song(&self, song: &Song, tries: u32) -> Option<Task> {
        let bitrate = bitrate(song.ms, tries)?;
        let channels = if bitrate < 48_000 { 1 } else { 2 };
        Some(self.get(
            &format!("/Audio/{}/stream.ogg", song.id),
            &format!("&audioCodec=opus&audioBitRate={bitrate}&maxAudioChannels={channels}"),
            ANSWER_BYTES,
        ))
    }

    pub fn like(&self, song: &str, liked: bool) -> Task {
        Task::Post {
            url: self.url(&format!("/UserItems/{song}/UserData"), ""),
            body: format!("{{\"IsFavorite\":{liked}}}"),
            content_type: "application/json".to_owned(),
            credential: None,
            headers: Vec::new(),
            max_bytes: 64 * 1024,
        }
    }

    pub fn report(&self, moment: Moment, song: &str, ms: u32, paused: bool) -> Task {
        let path = match moment {
            Moment::Started => "/Sessions/Playing",
            Moment::Progress => "/Sessions/Playing/Progress",
            Moment::Stopped => "/Sessions/Playing/Stopped",
        };
        Task::Post {
            url: self.url(path, ""),
            body: format!(
                "{{\"ItemId\":\"{song}\",\"PositionTicks\":{},\"IsPaused\":{paused},\
                 \"CanSeek\":true,\"PlayMethod\":\"Transcode\"}}",
                u64::from(ms) * 10_000
            ),
            content_type: "application/json".to_owned(),
            credential: None,
            headers: Vec::new(),
            max_bytes: 64 * 1024,
        }
    }
}

fn bitrate(ms: u32, tries: u32) -> Option<u64> {
    let fits = SONG_BYTES * 8 * 1000 / u64::from(ms.max(1));
    // Each time one came out too large anyway, ask for a quarter less.
    let bitrate = (0..tries).fold(fits.min(MAX_BITRATE), |rate, _| rate * 3 / 4);
    (bitrate >= MIN_BITRATE).then_some(bitrate)
}

fn encoded(text: &str) -> String {
    use std::fmt::Write as _;
    text.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}

fn string(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn flag(value: Option<&Value>, key: &str) -> bool {
    value
        .and_then(|value| value.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn list(bytes: &[u8]) -> Option<Vec<Value>> {
    let value = kobo_json::parse(std::str::from_utf8(bytes).ok()?).ok()?;
    Some(value.get("Items")?.as_array()?.to_vec())
}

fn has_cover(item: &Value) -> bool {
    item.get("ImageTags")
        .is_some_and(|tags| tags.get("Primary").is_some())
}

fn entry(item: &Value) -> Option<Entry> {
    let year = item.get("ProductionYear").and_then(Value::as_i64);
    let count = item.get("ChildCount").and_then(Value::as_i64);
    let detail = match (string(item, "Type").as_str(), year, count) {
        ("MusicAlbum", Some(year), _) => format!("{} \u{b7} {year}", string(item, "AlbumArtist")),
        ("MusicAlbum", None, _) => string(item, "AlbumArtist"),
        ("Playlist", _, Some(1)) => "1 song".to_owned(),
        ("Playlist", _, Some(count)) => format!("{count} songs"),
        _ => String::new(),
    };
    let id = string(item, "Id");
    (!id.is_empty()).then(|| Entry {
        id,
        name: string(item, "Name"),
        detail,
        cover: has_cover(item),
    })
}

fn song(item: &Value) -> Option<Song> {
    let artists: Vec<&str> = item
        .get("Artists")
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let id = string(item, "Id");
    if id.is_empty() || string(item, "Type") != "Audio" {
        return None;
    }
    let cover = if item
        .get("AlbumPrimaryImageTag")
        .and_then(Value::as_str)
        .is_some()
    {
        Some(string(item, "AlbumId")).filter(|album| !album.is_empty())
    } else {
        has_cover(item).then(|| id.clone())
    };
    Some(Song {
        name: string(item, "Name"),
        artist: if artists.is_empty() {
            string(item, "AlbumArtist")
        } else {
            artists.join(", ")
        },
        album: string(item, "Album"),
        ms: item
            .get("RunTimeTicks")
            .and_then(Value::as_i64)
            .and_then(|ticks| u32::try_from(ticks / 10_000).ok())
            .unwrap_or(0),
        liked: flag(item.get("UserData"), "IsFavorite"),
        lyrics: flag(Some(item), "HasLyrics"),
        cover,
        id,
    })
}

pub fn entries(bytes: &[u8]) -> Option<Vec<Entry>> {
    Some(list(bytes)?.iter().filter_map(entry).collect())
}

pub fn songs(bytes: &[u8]) -> Option<Vec<Song>> {
    Some(list(bytes)?.iter().filter_map(song).collect())
}

/// Artists first, then albums, then songs: the fewer there are of a kind, the
/// likelier one of them is what was meant.
pub fn found(bytes: &[u8]) -> Option<Vec<Found>> {
    let mut found: Vec<Found> = list(bytes)?
        .iter()
        .filter_map(|item| match string(item, "Type").as_str() {
            "MusicArtist" => entry(item).map(Found::Artist),
            "MusicAlbum" => entry(item).map(Found::Album),
            _ => song(item).map(Found::Song),
        })
        .collect();
    found.sort_by_key(|one| match one {
        Found::Artist(_) => 0,
        Found::Album(_) => 1,
        Found::Song(_) => 2,
    });
    Some(found)
}

pub fn lines(bytes: &[u8]) -> Option<Vec<Line>> {
    let value = kobo_json::parse(std::str::from_utf8(bytes).ok()?).ok()?;
    let lines: Vec<Line> = value
        .get("Lyrics")?
        .as_array()?
        .iter()
        .map(|line| Line {
            ms: line
                .get("Start")
                .and_then(Value::as_i64)
                .and_then(|ticks| u32::try_from(ticks / 10_000).ok()),
            text: string(line, "Text").trim().to_owned(),
        })
        .filter(|line| !line.text.is_empty())
        .collect();
    Some(lines)
}

/// A list kept between runs, so the library is there before the network is.
pub fn encode(entries: &[Entry]) -> Vec<u8> {
    let clean = |text: &str| text.replace(['\t', '\n'], " ");
    let mut out = String::new();
    for entry in entries {
        for part in [
            entry.id.as_str(),
            if entry.cover { "\t1\t" } else { "\t0\t" },
            &clean(&entry.name),
            "\t",
            &clean(&entry.detail),
            "\n",
        ] {
            out.push_str(part);
        }
    }
    out.into_bytes()
}

pub fn decode(bytes: &[u8]) -> Vec<Entry> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, '\t');
            Some(Entry {
                id: parts.next()?.to_owned(),
                cover: parts.next()? == "1",
                name: parts.next()?.to_owned(),
                detail: parts.next()?.to_owned(),
            })
        })
        .collect()
}

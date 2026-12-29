//! Woodruff Home Universal Search. Only the opt-in trusted TV private key is persisted; PINs and catalogues are not.
use serde_json::Value;
use std::{collections::HashSet, io::Read, sync::{Arc, Mutex, OnceLock, mpsc}, time::{Duration, Instant}};
use crate::app_artwork::Artwork;

pub const CATEGORIES: [&str; 8] = ["Movies", "Series", "Live TV", "On now", "Upcoming", "Sport", "Arcade", "ROG Ally"];
const ALLY_CATEGORY: usize = 7;
const ALLY_BASE: &str = "https://192.168.1.92:8767/v1";
const ALLY_CURL: &str = "/usr/bin/curl --config /media/developer/woodruff/ally-tvbridge-v1/auth.curl --cacert /media/developer/woodruff/ally-tvbridge-v1/cert.pem --noproxy '*' --proto '=https' --max-redirs 0 --no-location --connect-timeout 4 --max-time 10 -sS";
const PREVIEW_SIZE: usize = 3;
pub const RAIL_SIZE: usize = 4;
pub const VIEW_ROWS: usize = 2;
const TYPE_DELAY: Duration = Duration::from_millis(450);
const BASE: &str = "http://192.168.1.235:8765";
const ROOT: &str = "/storage/emulated/0/WoodruffArcade/Games/";
const RA: &str = "com.retroarch.ra32";
const LIMIT: usize = 2 * 1024 * 1024;
const MAX_ROWS: usize = 600;

#[derive(Clone, Debug)]
pub enum Action {
    Play { id: String, season: u64, episode: u64 },
    Series(String),
    Sport(String),
    Game { path: String, core: &'static str },
    AllyGame { id: String },
    AllyUnavailable,
    AllyPlatform { key: String },
    LegacyArcade,
    Unavailable,
}
#[derive(Clone)]
pub struct Item {
    pub category: usize,
    pub title: String,
    pub detail: String,
    pub action: Action,
    poster: String,
    pub artwork: Option<Arc<Artwork>>,
}
impl Item {
    fn new(category: usize, title: String, detail: String, action: Action, poster: String) -> Self {
        Self { category, title, detail, action, poster, artwork: None }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keyboard { Query, Pair }
#[derive(Clone)]
enum Job { Pair, Reconnect, Search(String, bool), AllyPlatforms, AllyLibrary(String, usize), Episodes(String), Play(Action, Option<String>), Artwork(Vec<String>) }
enum Reply { Library(Vec<Item>, usize, usize), Partial(Vec<Item>), Rows(Vec<Item>, String, Option<Failure>), Poster(String, Option<Arc<Artwork>>), Finished, Paired(Option<Arc<Vec<u8>>>), Error(Failure), Launched }
#[derive(Clone, Copy)]
#[derive(Debug)]
enum Failure { Pair, Locked, Offline, Loading, Invalid, Arcade, ArcadeService, ArcadeAdapter, Launch, Hdmi, AllyOffline, AllyLaunch, AllyUnconfirmed, AllyHdmi, AllySwitchBlocked }
impl Failure {
    fn message(self) -> &'static str {
        match self {
            Self::Pair => "Pairing expired. Open IPVIO Phone Search and enter the new code.",
            Self::Locked => "IPVIO pairing is locked. Wait one minute before trying again.",
            Self::Offline => "IPVIO is offline. Open Phone Search on the Firestick, then Retry.",
            Self::Loading => "IPVIO is loading its catalogue. Retry shortly.",
            Self::Invalid => "The service returned an unexpected response. Retry.",
            Self::Arcade => "Arcade catalogue scan did not complete.",
            Self::ArcadeService => "The TV service could not run the Arcade adapter.",
            Self::ArcadeAdapter => "Arcade adapter failed. Check Firestick connectivity.",
            Self::Launch => "Launch was not confirmed. HDMI has not been switched.",
            Self::Hdmi => "Launch accepted, but HDMI switching failed. Select HDMI 2 manually.",
            Self::AllyOffline => "ROG Ally unavailable. Check the Ally and TV bridge.",
            Self::AllyLaunch => "Ally launch rejected. Close any active game and check Playnite.",
            Self::AllyUnconfirmed => "Ally launch was not confirmed. Check HDMI 3 before retrying.",
            Self::AllySwitchBlocked => "The previous game did not exit normally. No game was force-closed. Retry when it is ready.",
            Self::AllyHdmi => "Ally reported a game start. Select HDMI 3 manually if needed.",
        }
    }
}

pub struct Search {
    pub arcade_mode: bool,
    pub arcade_from_dock: bool,
    pub legacy_requested: bool,
    pub library_key: Option<String>,
    pub library_offset: usize,
    pub library_total: usize,
    pub query: String,
    pub draft: String,
    code: String,
    trusted: Option<Arc<Vec<u8>>>,
    cache_loaded: bool,
    verified: bool,
    pub keyboard: Option<Keyboard>,
    pub rows: Vec<Item>,
    pub page: usize,
    offsets: [usize; CATEGORIES.len()],
    pub detail: Option<String>,
    previous_rows: Vec<Item>,
    previous_page: usize,
    previous_offsets: [usize; CATEGORIES.len()],
    pub season: Option<u64>,
    pub confirm: Option<Item>,
    pub busy: bool,
    pub launching: bool,
    pub launching_ally: bool,
    pub status: String,
    rx: Option<mpsc::Receiver<Reply>>,
    // Artwork has its own channel: poster loading cannot replace a search or launch receiver.
    art_rx: Option<mpsc::Receiver<Reply>>,
    art_attempted: HashSet<String>,
    refreshed: Instant,
    retry_after: Option<Instant>,
    pending_query: Option<Instant>,
    discard_search: bool,
    partial_ready: bool,
}
impl Default for Search {
    fn default() -> Self {
        Self { arcade_mode: false, arcade_from_dock: false, legacy_requested: false, library_key: None, library_offset: 0, library_total: 0, query: String::new(), draft: String::new(), code: String::new(), trusted: None, cache_loaded: false, verified: false,
            keyboard: None, rows: vec![], page: 0, offsets: [0; CATEGORIES.len()], detail: None,
            previous_rows: vec![], previous_page: 0, previous_offsets: [0; CATEGORIES.len()], season: None, confirm: None, busy: false, launching: false, launching_ally: false,
            status: String::new(), rx: None, art_rx: None, art_attempted: HashSet::new(), refreshed: Instant::now(), retry_after: None, pending_query: None, discard_search: false, partial_ready: false }
    }
}
impl Search {
    pub fn open_mode(&mut self, arcade: bool, dock: bool) {
        let retain_query = !arcade && !self.arcade_mode;
        self.dismiss();
        self.arcade_mode = arcade;
        self.arcade_from_dock = dock;
        self.legacy_requested = false;
        if !retain_query { self.query.clear(); }
        self.library_key = None;
        if !arcade && !self.cache_loaded {
            self.cache_loaded = true;
            self.trusted = load_tv_key();
        }
        if !arcade && !self.verified && self.trusted.is_some() {
            self.start(Job::Reconnect);
        } else { self.search(); }
    }
    pub fn browse_consoles(&mut self) {
        if self.launching { return; }
        self.dismiss();
        self.query.clear();
        self.library_key = None;
        self.search();
    }
    pub fn retry(&mut self) {
        if self.busy || self.launching { return; }
        if let Some(key) = self.library_key.clone() {
            self.start(Job::AllyLibrary(key, self.library_offset));
        } else if !self.arcade_mode && !self.verified && self.trusted.is_some() {
            self.start(Job::Reconnect);
        } else { self.search(); }
    }
    pub fn library_page(&mut self, delta: i32) {
        if self.busy || self.launching { return; }
        if let Some(key) = self.library_key.clone() {
            let next = if delta < 0 { self.library_offset.saturating_sub(24) }
                else { self.library_offset.saturating_add(24) };
            if next != self.library_offset && next < self.library_total {
                self.start(Job::AllyLibrary(key, next));
            }
        }
    }
    pub fn edit(&mut self, field: Keyboard) {
        self.keyboard = Some(field);
        self.draft = if field == Keyboard::Query { self.query.clone() } else { String::new() };
        if field == Keyboard::Query && !self.busy { self.load_artwork(); }
    }
    pub fn key(&mut self, index: usize) -> bool {
        let Some(field) = self.keyboard else { return false; };
        let Some(&key) = crate::state::KEYS.get(index) else { return false; };
        match key {
            "Done" => {
                if field == Keyboard::Pair {
                    if self.draft.len() != 4 || !self.draft.bytes().all(|b| b.is_ascii_digit()) {
                        self.status = "Enter the four-digit pairing code.".into();
                        return false;
                    }
                    if self.retry_after.is_some_and(|t| Instant::now() < t) {
                        self.status = Failure::Locked.message().into();
                        return false;
                    }
                    self.code = std::mem::take(&mut self.draft);
                    self.trusted = None;
                    self.verified = false;
                } else {
                    self.draft.clear();
                    if self.pending_query.is_some() {
                        self.pending_query = Some(Instant::now());
                    }
                }
                self.keyboard = None;
                if field == Keyboard::Pair { self.start(Job::Pair); }
                else if !self.busy && self.pending_query.is_none() { self.load_artwork(); }
                return true;
            }
            "Delete" => { self.draft.pop(); }
            "Clear" => self.draft.clear(),
            _ => {
                let key = if key == "Space" { " " } else { key };
                if field == Keyboard::Query && self.draft.chars().count() < 80
                    || field == Keyboard::Pair && self.draft.len() < 4 && key.bytes().all(|b| b.is_ascii_digit()) {
                    self.draft.push_str(key);
                }
            }
        }
        if field == Keyboard::Query {
            self.queue_query(self.draft.trim().to_owned());
        }
        false
    }
    pub fn paired(&self) -> bool { self.verified }
    pub fn clear_query(&mut self) {
        if self.launching { return; }
        self.draft.clear();
        self.queue_query(String::new());
    }
    fn queue_query(&mut self, query: String) {
        if self.launching || self.query == query { return; }
        self.query = query;
        self.library_key = None;
        self.detail = None;
        self.previous_rows.clear();
        self.season = None;
        self.confirm = None;
        self.rows.clear();
        self.reset_artwork_requests();
        self.reset_scroll();
        // A running network search is allowed to finish, but its results cannot
        // overwrite newer input. Artwork work can be discarded immediately.
        self.discard_search = self.busy;
        self.partial_ready = false;
        if !self.busy { self.rx = None; }
        self.pending_query = (self.arcade_mode || !self.query.is_empty()).then(|| Instant::now() + TYPE_DELAY);
        self.status = if self.query.is_empty() { "Search films, programmes, sport or games.".into() }
            else { "Searching…".into() };
    }
    pub fn search(&mut self) {
        if self.launching || self.busy { return; }
        self.pending_query = None;
        self.discard_search = false;
        self.detail = None;
        self.library_key = None;
        self.previous_rows.clear();
        self.season = None;
        self.confirm = None;
        self.rows.clear();
        self.reset_artwork_requests();
        self.reset_scroll();
        self.rx = None;
        self.busy = false;
        if self.query.is_empty() {
            if self.arcade_mode { self.start(Job::AllyPlatforms); }
            else { self.status = "Search films, programmes, sport or games.".into(); }
            return;
        }
        self.start(Job::Search(self.query.clone(), self.arcade_mode));
    }
    pub fn select(&mut self, index: usize) {
        if self.launching || (self.busy && !self.partial_ready) { return; }
        let Some(item) = self.rows.get(index).cloned() else { return; };
        // Opening a series replaces the worker with its episode request.
        // A movie confirmation leaves the read-only search running so Cancel
        // returns to the complete result set.
        if self.partial_ready && matches!(&item.action,Action::Series(_)) {
            self.rx = None;
            self.busy = false;
            self.partial_ready = false;
        }
        let was_typing = self.keyboard == Some(Keyboard::Query);
        self.keyboard = None;
        if was_typing { self.ensure_visible(index); }
        self.draft.clear();
        self.pending_query = None;
        match &item.action {
            Action::LegacyArcade => { self.legacy_requested = true; }
            Action::AllyPlatform { key } => {
                self.detail = Some(item.title.clone());
                self.library_key = Some(key.clone());
                self.library_offset = 0;
                self.library_total = 0;
                self.previous_rows = std::mem::take(&mut self.rows);
                self.previous_page = self.page;
                self.previous_offsets = self.offsets;
                self.reset_scroll();
                self.start(Job::AllyLibrary(key.clone(), 0));
            }
            Action::Series(id) => {
                self.detail = Some(item.title.clone());
                self.previous_rows = std::mem::take(&mut self.rows);
                self.previous_page = self.page;
                self.previous_offsets = self.offsets;
                self.season = None;
                self.reset_scroll();
                self.start(Job::Episodes(id.clone()));
            }
            Action::Unavailable => self.status = "No matching broadcast channel is available.".into(),
            Action::AllyUnavailable => self.status = "This game is in the Ally library but is not installed. Launch is unavailable.".into(),
            _ => self.confirm = Some(item),
        }
    }
    pub fn confirm_launch(&mut self) {
        if self.launching { return; }
        if let Some(item) = self.confirm.take() {
            let expected = match item.category {
                0 | 2 => Some(item.title.clone()),
                1 => self.detail.clone(),
                3 | 4 => item.detail.split(" · ").next().map(str::to_owned),
                _ => None,
            };
            self.start(Job::Play(item.action, expected));
        }
    }
    pub fn back(&mut self) -> bool {
        if self.launching { return true; }
        if self.keyboard.take().is_some() {
            self.draft.clear();
            if !self.busy && self.pending_query.is_none() { self.load_artwork(); }
            return true;
        }
        if self.confirm.take().is_some() { return true; }
        if self.detail.take().is_some() {
            self.library_key = None;
            self.rx = None;
            self.busy = false;
            self.rows = std::mem::take(&mut self.previous_rows);
            self.season = None;
            self.page = self.previous_page;
            self.offsets = self.previous_offsets;
            self.status = format!("{} results", self.rows.len());
            self.load_artwork();
            return true;
        }
        self.dismiss();
        false
    }
    pub fn seasons(&self) -> Vec<u64> {
        let mut seasons: Vec<_> = self.rows.iter().filter_map(|row| match &row.action {
            Action::Play { season, .. } => Some(*season), _ => None,
        }).collect();
        seasons.sort_unstable();
        seasons.dedup();
        seasons
    }
    pub fn visible(&self) -> Vec<usize> {
        self.rows.iter().enumerate().filter(|(_, row)| {
            self.season.is_none_or(|s| matches!(&row.action, Action::Play { season, .. } if *season == s))
        }).map(|(i, _)| i).collect()
    }
    /// One horizontal rail per category (or per selected season).
    pub fn groups(&self) -> Vec<Vec<usize>> {
        let mut groups = result_groups(&self.rows, &self.visible(), self.detail.is_some());
        if self.arcade_mode && self.detail.is_none() {
            groups.sort_by_key(|g| if self.rows[g[0]].category == ALLY_CATEGORY { 0 } else { 1 });
        }
        groups
    }
    fn reset_scroll(&mut self) {
        self.page = 0;
        self.offsets = [0; CATEGORIES.len()];
    }
    pub fn set_season(&mut self, season: u64) {
        if self.season != Some(season) {
            self.season = Some(season);
            self.reset_scroll();
            self.load_artwork();
        }
    }
    pub fn rail_offset(&self, group: &[usize]) -> usize {
        group.first().map_or(0, |&i| {
            self.offsets[self.rows[i].category].min(group.len().saturating_sub(RAIL_SIZE))
        })
    }
    pub fn rail_window<'a>(&self, group: &'a [usize]) -> &'a [usize] {
        let start = self.rail_offset(group);
        &group[start..(start + RAIL_SIZE).min(group.len())]
    }
    pub fn window(&self) -> Vec<Vec<usize>> {
        self.groups().into_iter().skip(self.page).take(VIEW_ROWS)
            .map(|group| self.rail_window(&group).to_vec()).collect()
    }
    pub fn preview(&self) -> Vec<usize> {
        let groups = self.groups();
        let mut picked = Vec::new();
        let mut seen = [false; CATEGORIES.len()];
        for row in &groups {
            if let Some(&first) = row.first() {
                let kind = self.rows[first].category;
                if !seen[kind] {
                    seen[kind] = true;
                    picked.push(first);
                }
            }
            if picked.len() == PREVIEW_SIZE { return picked; }
        }
        for i in groups.into_iter().flatten() {
            if !picked.contains(&i) { picked.push(i); }
            if picked.len() == PREVIEW_SIZE { break; }
        }
        picked
    }
    /// Left/right stays within a single category, advancing one card at a
    /// time. Each category remembers its own horizontal position.
    pub fn move_horizontal(&mut self, current: usize, right: bool) -> Option<usize> {
        let groups = self.groups();
        let group = groups.iter().find(|g| g.contains(&current))?;
        let column = group.iter().position(|&i| i == current)?;
        let next = if right { column.checked_add(1)? } else { column.checked_sub(1)? };
        let target = *group.get(next)?;
        self.ensure_visible(target);
        Some(target)
    }
    /// Up/down moves between rails, preserving the visible card column.
    pub fn move_result(&mut self, current: usize, down: bool) -> Option<usize> {
        let groups = self.groups();
        let (row, column) = groups.iter().enumerate().find_map(|(r,g)| {
            g.iter().position(|&i| i == current).map(|c| (r,c))
        })?;
        let column = column.saturating_sub(self.rail_offset(&groups[row]));
        let next = if down { row.checked_add(1)? } else { row.checked_sub(1)? };
        let window = self.rail_window(groups.get(next)?);
        let target = *window.get(column.min(window.len().saturating_sub(1)))?;
        self.ensure_visible(target);
        Some(target)
    }
    pub fn ensure_visible(&mut self, current: usize) -> bool {
        if self.keyboard == Some(Keyboard::Query) { return self.preview().contains(&current); }
        let groups = self.groups();
        let Some((row, column)) = groups.iter().enumerate().find_map(|(r,g)| {
            g.iter().position(|&i| i == current).map(|c| (r,c))
        }) else { return false; };
        let group = &groups[row];
        let category = self.rows[current].category;
        let old_page = self.page;
        let old_offset = self.offsets[category];
        let mut offset = self.rail_offset(group);
        if column < offset { offset = column; }
        else if column >= offset + RAIL_SIZE { offset = column + 1 - RAIL_SIZE; }
        self.offsets[category] = offset.min(group.len().saturating_sub(RAIL_SIZE));
        if row < self.page { self.page = row; }
        else if row >= self.page + VIEW_ROWS { self.page = row + 1 - VIEW_ROWS; }
        if old_page != self.page || old_offset != self.offsets[category] { self.load_artwork(); }
        true
    }
    fn reset_artwork_requests(&mut self) {
        self.art_rx = None;
        self.art_attempted.clear();
    }
    fn replace_rows(&mut self, mut rows: Vec<Item>) {
        for item in &mut rows {
            if !item.poster.is_empty() && item.artwork.is_none() {
                if let Some(old) = self.rows.iter().find(|old| old.poster == item.poster && old.artwork.is_some()) {
                    item.artwork = old.artwork.clone();
                }
            }
        }
        self.rows = rows;
    }
    fn apply_artwork(&mut self, key: &str, artwork: Option<Arc<Artwork>>) {
        if let Some(art) = artwork {
            for row in &mut self.rows {
                if row.poster == key { row.artwork = Some(art.clone()); }
            }
        }
    }
    fn load_artwork(&mut self) {
        if self.launching || self.art_rx.is_some() || self.pending_query.is_some() { return; }
        let mut indices: Vec<_> = self.window().into_iter().flatten().collect();
        if self.keyboard == Some(Keyboard::Query) {
            for i in self.preview() {
                if !indices.contains(&i) { indices.push(i); }
            }
        }
        let mut posters = Vec::new();
        for i in indices {
            let item = &self.rows[i];
            if !item.poster.is_empty() && item.artwork.is_none() && self.art_attempted.insert(item.poster.clone()) {
                posters.push(item.poster.clone());
            }
        }
        if posters.is_empty() { return; }
        let (tx,rx) = mpsc::channel();
        self.art_rx = Some(rx);
        if std::thread::Builder::new().name("woodruff-artwork".into()).spawn(move || {
            run(Job::Artwork(posters),&IptvAuth::None,tx);
        }).is_err() { self.art_rx = None; }
    }
    pub fn dismiss(&mut self) {
        if self.launching { return; }
        self.keyboard = None;
        self.draft.clear();
        self.confirm = None;
        self.pending_query = None;
        self.discard_search = false;
        self.partial_ready = false;
        self.rx = None;
        self.reset_artwork_requests();
        self.busy = false;
    }
    fn start(&mut self, job: Job) {
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = true;
        self.partial_ready = false;
        self.launching = matches!(&job, Job::Play(..));
        if self.launching || matches!(&job, Job::AllyLibrary(..) | Job::Episodes(_)) { self.reset_artwork_requests(); }
        self.launching_ally = matches!(&job, Job::Play(Action::AllyGame { .. }, _));
        self.status = if self.launching_ally { "Starting on ROG Ally…" } else if self.launching { "Starting on Firestick…" } else { "Searching…" }.into();
        self.refreshed = Instant::now();
        let code = if matches!(&job, Job::Pair) {
            IptvAuth::Pin(self.code.clone())
        } else if matches!(&job, Job::Reconnect) || self.verified {
            self.trusted.clone().map(IptvAuth::Trusted)
                .unwrap_or_else(|| IptvAuth::Pin(self.code.clone()))
        } else { IptvAuth::None };
        let result = std::thread::Builder::new().name("woodruff-search".into()).spawn(move || {
            run(job, &code, tx);
        });
        if result.is_err() { self.rx = None; self.busy = false; self.launching = false; self.status = "Could not start search worker.".into(); }
    }
    /// Returns (redraw, close after confirmed successful launch).
    pub fn poll(&mut self, open: bool, safe_refresh: bool) -> (bool, bool) {
        let mut dirty = false;
        let mut close = false;
        while let Some(rx) = &self.rx {
            let reply = match rx.try_recv() {
                Ok(reply) => reply,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.rx = None;
                    if self.busy {
                        self.busy = false;
                        self.launching = false;
                        self.partial_ready = false;
                        if !self.discard_search { self.status = "Request ended. Retry.".into(); }
                        self.discard_search = false;
                        dirty = true;
                    }
                    break;
                }
            };
            dirty = true;
            match reply {
                Reply::Partial(rows) => {
                    if !self.discard_search && !rows.is_empty() {
                        self.replace_rows(rows);
                        self.partial_ready = true;
                        self.load_artwork();
                        self.status = format!("{} results · Checking other sources…",self.rows.len());
                    }
                }
                Reply::Library(rows, offset, total) => {
                    self.rx = None;
                    self.busy = false;
                    self.partial_ready = false;
                    if self.discard_search { self.discard_search = false; continue; }
                    self.replace_rows(rows);
                    self.library_offset = offset;
                    self.library_total = total;
                    self.status = format!("{} games in this collection", total);
                    self.reset_scroll();
                    self.load_artwork();
                }
                Reply::Rows(rows, status, auth_failure) => {
                    self.rx = None;
                    self.busy = false;
                    self.partial_ready = false;
                    if let Some(error) = auth_failure { self.auth_error(error); }
                    if self.discard_search {
                        self.discard_search = false;
                        continue;
                    }
                    self.replace_rows(rows);
                    self.status = status;
                    if self.detail.is_some() { self.season = self.seasons().first().copied(); }
                    self.load_artwork();
                }
                Reply::Poster(..) | Reply::Finished => {}, // artwork is received separately below
                Reply::Paired(trusted) => {
                    self.rx = None; self.busy = false; self.verified = true;
                    self.trusted = trusted;
                    if self.trusted.is_some() { self.code.clear(); }
                    if open { self.search(); }
                    if self.query.is_empty() {
                        self.status = if self.trusted.is_some() { "Trusted TV connected · Search films, programmes, sport or games." }
                            else { "Paired for this session · Allow Woodruff TV pairing on the Firestick to remember it." }.into();
                    }
                }
                Reply::Launched => { self.rx = None; self.busy = false; self.launching = false; self.status.clear(); close = true; }
                Reply::Error(error) => {
                    self.rx = None; self.busy = false; self.launching = false;
                    self.auth_error(error);
                    if !self.discard_search { self.status = error.message().into(); }
                    self.discard_search = false;
                }
            }
        }
        while let Some(rx) = &self.art_rx {
            match rx.try_recv() {
                Ok(Reply::Poster(key, artwork)) => { self.apply_artwork(&key, artwork); dirty = true; }
                Ok(Reply::Finished) | Err(mpsc::TryRecvError::Disconnected) => { self.art_rx = None; break; }
                Err(mpsc::TryRecvError::Empty) => break,
                Ok(_) => {},
            }
        }
        if open && !self.launching && !self.discard_search { self.load_artwork(); }
        if open && !self.busy && !self.launching
            && self.pending_query.is_some_and(|deadline| Instant::now() >= deadline) {
            self.search();
            dirty = true;
        }
        if open && safe_refresh && self.rx.is_none() && !self.busy && self.keyboard.is_none()
            && self.detail.is_none() && self.confirm.is_none()
            && self.pending_query.is_none() && !self.query.is_empty()
            && self.refreshed.elapsed() >= Duration::from_secs(90) {
            // Never replace a result while the user is focused on it.
            self.search();
            dirty = true;
        }
        (dirty, close)
    }
    fn auth_error(&mut self, error: Failure) {
        if matches!(error, Failure::Pair | Failure::Locked) { self.code.clear(); self.trusted = None; self.verified = false; }
        if matches!(error, Failure::Locked) { self.retry_after = Some(Instant::now() + Duration::from_secs(60)); }
    }
}

fn result_groups(rows: &[Item], visible: &[usize], episode_detail: bool) -> Vec<Vec<usize>> {
    if episode_detail {
        return if visible.is_empty() { vec![] } else { vec![visible.to_vec()] };
    }
    let mut buckets: [Vec<usize>; CATEGORIES.len()] = std::array::from_fn(|_| Vec::new());
    for &i in visible {
        if let Some(bucket) = buckets.get_mut(rows[i].category) { bucket.push(i); }
    }
    buckets.into_iter().filter(|bucket| !bucket.is_empty()).collect()
}

fn agent(seconds: u64) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(seconds)))
        .max_redirects(0).proxy(None).http_status_as_error(false).build().new_agent()
}
#[derive(Clone)]
enum IptvAuth { None, Pin(String), Trusted(Arc<Vec<u8>>) }
impl IptvAuth {
    fn is_empty(&self) -> bool { matches!(self, Self::None) || matches!(self, Self::Pin(p) if p.is_empty()) }
}
fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len()*2);
    for &b in bytes { result.push(HEX[(b>>4) as usize] as char); result.push(HEX[(b&15) as usize] as char); }
    result
}
fn signing_message(nonce: &str, endpoint: &str, params: &[(&str,&str)]) -> Vec<u8> {
    use std::fmt::Write;
    let mut params = params.to_vec();
    params.sort_by(|a,b| a.0.cmp(b.0));
    let mut msg = format!("woodruff-ipvio-v1\n{nonce}\n{endpoint}\n");
    for (k,v) in params { let _ = write!(&mut msg,"{}:{}{}:{}",k.len(),k,v.len(),v); }
    msg.into_bytes()
}
fn tv_key_pair(bytes: &[u8]) -> Option<ring::signature::EcdsaKeyPair> {
    ring::signature::EcdsaKeyPair::from_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING, bytes, &ring::rand::SystemRandom::new()
    ).ok()
}
#[cfg(all(feature="webos", unix, not(test)))]
fn tv_key_path() -> Option<std::path::PathBuf> {
    Some(crate::storage::default_path(true).ok()?.parent()?.join(".woodruff-ipvio-key"))
}
#[cfg(all(feature="webos", unix, not(test)))]
fn load_tv_key() -> Option<Arc<Vec<u8>>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = tv_key_path()?;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } || meta.len() > 1024 { return None; }
    let mut bytes = Vec::new();
    f.take(1025).read_to_end(&mut bytes).ok()?;
    tv_key_pair(&bytes)?;
    Some(Arc::new(bytes))
}
#[cfg(not(all(feature="webos", unix, not(test))))]
fn load_tv_key() -> Option<Arc<Vec<u8>>> { None }
#[cfg(all(feature="webos", unix, not(test)))]
fn get_or_create_tv_key() -> Option<Arc<Vec<u8>>> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    if let Some(key) = load_tv_key() { return Some(key); }
    let path = tv_key_path()?;
    let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING, &ring::rand::SystemRandom::new()).ok()?;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW).open(&path).ok()?;
    if file.write_all(pkcs8.as_ref()).and_then(|_| file.sync_all()).is_err() {
        let _ = std::fs::remove_file(path);
        return None;
    }
    Some(Arc::new(pkcs8.as_ref().to_vec()))
}
#[cfg(not(all(feature="webos", unix, not(test))))]
fn get_or_create_tv_key() -> Option<Arc<Vec<u8>>> { None }

fn valid_state(v: &Value) -> Result<(), Failure> {
    if v["a"].is_boolean() && v["pl"].is_boolean() && v["t"].is_string() { Ok(()) } else { Err(Failure::Invalid) }
}
fn remember_tv(pin: &IptvAuth) -> Option<Arc<Vec<u8>>> {
    use ring::signature::KeyPair;
    let key = get_or_create_tv_key()?;
    let public = hex_bytes(tv_key_pair(&key)?.public_key().as_ref());
    let result = api(pin,"woodruff_enroll",&[("key",&public)]).ok()?;
    if result["ok"].as_bool() != Some(true) { return None; }
    valid_state(&api(&IptvAuth::Trusted(key.clone()),"state",&[]).ok()?).ok()?;
    Some(key)
}
fn api(code: &IptvAuth, endpoint: &str, params: &[(&str, &str)]) -> Result<Value, Failure> {
    let agent = agent(if endpoint == "state" { 3 } else { 15 });
    let mut request = agent.get(format!("{BASE}/api/{endpoint}")).header("Accept", "application/json");
    match code {
        IptvAuth::None => return Err(Failure::Pair),
        IptvAuth::Pin(pin) => {
            if pin.len() != 4 || !pin.bytes().all(|b| b.is_ascii_digit()) { return Err(Failure::Pair); }
            request = request.query("code", pin.as_str());
        }
        IptvAuth::Trusted(key) => {
            // Every request signs a short-lived one-use challenge and its precise action parameters.
            let challenge = decode_json(agent.get(format!("{BASE}/api/woodruff_challenge")).header("Accept","application/json").call().map_err(|_| Failure::Offline)?)?;
            let nonce = challenge["nonce"].as_str().filter(|n| n.len()==64 && n.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())).ok_or(Failure::Pair)?;
            let pair = tv_key_pair(key).ok_or(Failure::Pair)?;
            let sig = pair.sign(&ring::rand::SystemRandom::new(), &signing_message(nonce,endpoint,params)).map_err(|_| Failure::Pair)?;
            request = request.query("wr_nonce",nonce).query("wr_sig",hex_bytes(sig.as_ref()));
        }
    }
    for &(k,v) in params { request = request.query(k,v); }
    decode_json(request.call().map_err(|_| Failure::Offline)?)
}
fn decode_json(mut response: ureq::http::Response<ureq::Body>) -> Result<Value, Failure> {
    match response.status().as_u16() {
        403 => return Err(Failure::Pair), 429 => return Err(Failure::Locked),
        200 => {}, _ => return Err(Failure::Invalid),
    }
    let mut bytes = vec![];
    response.body_mut().as_reader().take(LIMIT as u64 + 1).read_to_end(&mut bytes).map_err(|_| Failure::Invalid)?;
    if bytes.len() > LIMIT { return Err(Failure::Invalid); }
    serde_json::from_slice(&bytes).map_err(|_| Failure::Invalid)
}
fn field(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(300).collect()
}
fn id(v: &Value, k: &str) -> Option<String> {
    v[k].as_str().filter(|s| !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control)).map(str::to_owned)
}
fn array(v: &Value) -> Result<&Vec<Value>, Failure> { v.as_array().ok_or(Failure::Invalid) }
fn time_label(n: u64) -> String {
    use time::{OffsetDateTime, UtcOffset};
    let Ok(t) = OffsetDateTime::from_unix_timestamp(n as i64) else { return String::new(); };
    let offset = UtcOffset::local_offset_at(t).unwrap_or(UtcOffset::UTC);
    let t = t.to_offset(offset);
    format!("{:02}/{:02} {:02}:{:02}", t.day(), u8::from(t.month()), t.hour(), t.minute())
}
fn play(id: String) -> Action { Action::Play { id, season: 0, episode: 0 } }
fn media(v: &Value, category: usize) -> Result<Vec<Item>, Failure> {
    if v["loading"].as_bool() == Some(true) { return Err(Failure::Loading); }
    let a = array(&v[["m", "s", "l"][category]])?;
    Ok(a.iter().take(MAX_ROWS).filter_map(|x| {
        let id = id(x, "id")?;
        let title = field(x,"t");
        if title.is_empty() { return None; }
        let mut detail = field(x,"g");
        if category == 2 && !field(x,"np").is_empty() { detail = format!("Now · {}",field(x,"np")); }
        else if let Some(y) = x["y"].as_u64().filter(|y| *y > 0) { detail = format!("{y} · {detail}"); }
        let action = if category == 1 { Action::Series(id) } else { play(id) };
        let poster = x["p"].as_str().filter(|s| s.len() <= 4096).unwrap_or("").to_owned();
        Some(Item::new(category,title,detail,action,poster))
    }).collect())
}
fn programmes(v: &Value, category: usize) -> Result<Vec<Item>, Failure> {
    Ok(array(v)?.iter().take(MAX_ROWS).filter_map(|x| {
        let id = id(x,"id")?;
        let title = field(x,"t");
        let s = x["s"].as_u64()?;
        let e = x["e"].as_u64()?;
        if title.is_empty() || e <= s || e <= crate::state::unix_now() { return None; }
        Some(Item::new(category,title,format!("{} · {} – {}",field(x,"c"),time_label(s),time_label(e)),play(id),String::new()))
    }).collect())
}
fn sports(v: &Value, q: &str) -> Result<Vec<Item>, Failure> {
    if v["off"].as_bool() == Some(true) { return Ok(vec![]); }
    let q = q.to_lowercase();
    Ok(array(&v["g"])?.iter().take(MAX_ROWS).filter_map(|x| {
        let key = id(x,"k")?;
        let state = x["st"].as_u64()?;
        if state > 1 { return None; }
        let mut title = field(x,"ti");
        if title.is_empty() { title = format!("{} vs {}",field(x,"h"),field(x,"a")); }
        let league = field(x,"lg");
        if !format!("{title} {league}").to_lowercase().contains(&q) { return None; }
        let watch = x["w"].as_bool() == Some(true);
        let when = if state == 1 { format!("LIVE · {}",field(x,"d")) } else { time_label(x["t"].as_u64()?) };
        let detail = format!("{league} · {when} · {}",if watch {"Channel matched"} else {"No channel match"});
        Some(Item::new(5,title,detail,if watch { Action::Sport(key) } else { Action::Unavailable },String::new()))
    }).collect())
}
fn episodes(v: &Value, series: &str) -> Result<Vec<Item>, Failure> {
    let mut rows: Vec<_> = array(v)?.iter().take(MAX_ROWS).filter_map(|x| {
        let s = x["s"].as_u64()?;
        let e = x["n"].as_u64()?;
        let title = field(x,"t");
        Some(Item::new(1,format!("S{s:02} E{e:02} · {title}"),format!("Season {s} · Episode {e}"),
            Action::Play { id: series.into(), season: s, episode: e },String::new()))
    }).collect();
    rows.sort_by_key(|r| match &r.action { Action::Play { season, episode, .. } => (*season,*episode), _ => (0,0) });
    Ok(rows)
}

fn poster(url: &str) -> Option<Arc<Artwork>> {
    if let Some(id) = url.strip_prefix("ally-cover:") {
        if !ally_uuid(id) { return None; }
        static COVERS: OnceLock<Mutex<std::collections::HashMap<String, Arc<Artwork>>>> = OnceLock::new();
        let cache = COVERS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        if let Some(art) = cache.lock().ok()?.get(id).cloned() { return Some(art); }
        let v=ally_json(&format!("{ALLY_CURL} {ALLY_BASE}/artwork/{id}")).ok()?;
        if v["id"].as_str()!=Some(id) { return None; }
        use base64::Engine;
        let encoded=v["jpeg"].as_str()?;
        if encoded.len()>400000 { return None; }
        let bytes=base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
        let art=decode_poster(url,bytes)?;
        let mut cache=cache.lock().ok()?;
        if cache.len()>=96 { cache.clear(); }
        cache.insert(id.to_owned(),art.clone());
        return Some(art);
    }
    // No pairing code is ever attached to an artwork request, and redirects are disabled.
    let uri: ureq::http::Uri = url.parse().ok()?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.authority()?.as_str().contains('@') { return None; }
    let mut response = agent(4).get(url).call().ok()?;
    if !response.status().is_success() { return None; }
    let mut bytes = vec![];
    response.body_mut().as_reader().take(LIMIT as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > LIMIT { return None; }
    decode_poster(url,bytes)
}
fn decode_poster(url: &str, bytes: Vec<u8>) -> Option<Arc<Artwork>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048); limits.max_image_height = Some(2048); limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let pixels = reader.decode().ok()?.thumbnail(288, 384).into_rgba8();
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    Some(Arc::new(Artwork { key: format!("widget-image:woodruff-poster-{:x}",hasher.finish()), pixels, backdrop: [[24,32,44];2] }))
}

fn run(job: Job, code: &IptvAuth, tx: mpsc::Sender<Reply>) {
    let result = match job {
        Job::Pair | Job::Reconnect => {
            let result = api(code,"state",&[]).and_then(|v| valid_state(&v));
            let _ = tx.send(match result {
                Ok(()) => Reply::Paired(match code {
                    IptvAuth::Trusted(key) => Some(key.clone()),
                    IptvAuth::Pin(_) => remember_tv(code),
                    IptvAuth::None => None,
                }),
                Err(e) => Reply::Error(e),
            });
            return;
        }
        Job::Artwork(posters) => {
            for url in posters { let art = poster(&url); if tx.send(Reply::Poster(url,art)).is_err() { return; } }
            let _ = tx.send(Reply::Finished);
            return;
        }
        Job::Play(action, expected) => {
            let r = launch(code, action, expected.as_deref());
            let _ = tx.send(match r { Ok(()) => Reply::Launched, Err(e) => Reply::Error(e) });
            return;
        }
        Job::Episodes(id) => api(code,"eps",&[("id",&id)]).and_then(|v| episodes(&v,&id)),
        Job::AllyPlatforms => {
            let (mut rows, status) = match ally_platforms() {
                Ok(rows) => (rows, "Choose a console or collection".into()),
                Err(e) => (vec![], e.message().to_owned()),
            };
            rows.push(Item::new(6, "Fire Stick Arcade".into(), "Open existing arcade · HDMI 2".into(), Action::LegacyArcade, String::new()));
            let _ = tx.send(Reply::Rows(rows,status,None));
            return;
        }
        Job::AllyLibrary(key, offset) => {
            let result = ally_library(&key, offset);
            let _ = tx.send(match result {
                Ok((rows,total)) => Reply::Library(rows,offset,total),
                Err(e) => Reply::Error(e),
            });
            return;
        }
        Job::Search(q, arcade_only) => {
            let (rows,status,auth_failure) = combined_search(if arcade_only { &IptvAuth::None } else { code },&q,&tx,arcade_only);
            let _ = tx.send(Reply::Rows(rows,status,auth_failure));
            return;
        }
    };
    match result {
        Err(e) => { let _ = tx.send(Reply::Error(e)); }
        Ok(rows) => {
            let status = if rows.is_empty() { "No matching results.".into() } else { format!("{} results",rows.len()) };
            let _ = tx.send(Reply::Rows(rows,status,None));
        }
    }
}

fn rank_rows(rows: &mut [Item], q: &str) {
    let query = q.to_lowercase();
    rows.sort_by_cached_key(|r| {
        let title = r.title.to_lowercase();
        let rank = if title == query { 0 } else if title.starts_with(&query) { 1 } else if title.contains(&query) { 2 } else { 3 };
        (r.category,rank,title)
    });
}

fn combined_search(code: &IptvAuth, q: &str, tx: &mpsc::Sender<Reply>, arcade_only: bool) -> (Vec<Item>, String, Option<Failure>) {
    std::thread::scope(|scope| {
        let games = scope.spawn(|| arcade(q));
        let ally_games = scope.spawn(|| ally_search(q));
        let mut rows = Vec::new();
        let mut failures = Vec::new();
        if arcade_only { /* Games only: no IPTV authentication or calls. */ } else if code.is_empty() {
            failures.push(Failure::Pair);
        } else {
            // Validate the PIN with a single request before allowing further
            // calls. A stale PIN must not generate a burst of failed attempts.
            match api(code,"search",&[("q",q)]) {
                Ok(data) => {
                    for category in 0..=2 {
                        match media(&data,category) {
                            Ok(found) => rows.extend(found),
                            Err(error) => failures.push(error),
                        }
                    }
                    rank_rows(&mut rows,q);
                    // Media is usually available before the EPG and sports
                    // providers. Its indices remain stable in the final list.
                    let _ = tx.send(Reply::Partial(rows.clone()));
                    let now = scope.spawn(|| api(code,"prog",&[("q",q),("t","live")]).and_then(|v| programmes(&v,3)));
                    let upcoming = scope.spawn(|| api(code,"prog",&[("q",q),("t","up")]).and_then(|v| programmes(&v,4)));
                    let sport = scope.spawn(|| api(code,"sport",&[("v","today")]).and_then(|v| sports(&v,q)));
                    for result in [now.join(),upcoming.join(),sport.join()] {
                        match result.unwrap_or(Err(Failure::Invalid)) {
                            Ok(found) => rows.extend(found),
                            Err(error) => failures.push(error),
                        }
                    }
                }
                Err(error) => failures.push(error),
            }
        }
        match games.join().unwrap_or(Err(Failure::Arcade)) {
            Ok(found) => rows.extend(found),
            Err(error) => failures.push(error),
        }
        match ally_games.join().unwrap_or(Err(Failure::AllyOffline)) {
            Ok(found) => rows.extend(found),
            Err(error) => failures.push(error),
        }
        let auth = failures.iter().copied().find(|f| matches!(f,Failure::Locked))
            .or_else(|| failures.iter().copied().find(|f| matches!(f,Failure::Pair)));
        rank_rows(&mut rows,q);
        let mut status = if rows.is_empty() { "No matching results.".into() } else { format!("{} results",rows.len()) };
        if let Some(error) = auth {
            status.push_str(if code.is_empty() { " · Pair IPVIO for media." } else { " · " });
            if !code.is_empty() { status.push_str(error.message()); }
        }
        if failures.iter().any(|f| !matches!(f,Failure::Pair | Failure::Locked)) {
            status.push_str(" · Some sources unavailable. Retry.");
        }
        // Keep successful sources usable when another provider fails.
        (rows,status,if code.is_empty() { None } else { auth })
    })
}

// Use the existing root Homebrew service (same mechanism as v0.9.3 launchers).
// Never modify the existing Arcade or TiviMate scripts. No ADB authorisation bypass.
fn host(command: &str) -> Result<String, Failure> {
    #[cfg(all(feature="webos",target_os="linux",target_arch="arm"))]
    {
        let result = crate::luna::call_with_timeout("luna://org.webosbrew.hbchannel.service/exec",
            &serde_json::json!({"command":command}),Duration::from_secs(15)).map_err(|_| Failure::Launch)?;
        if result["returnValue"].as_bool() != Some(true) { return Err(Failure::Launch); }
        result["stdoutString"].as_str().map(str::to_owned).ok_or(Failure::Launch)
    }
    #[cfg(not(all(feature="webos",target_os="linux",target_arch="arm")))]
    { let _ = command; Err(Failure::Launch) }
}
fn hdmi() -> Result<(), Failure> {
    let output = host("/usr/bin/luna-send -n 1 -w 5000 luna://com.webos.applicationManager/launch '{\"id\":\"com.webos.app.hdmi2\"}'").map_err(|_| Failure::Hdmi)?;
    if serde_json::from_str::<Value>(output.trim()).ok().and_then(|v| v["returnValue"].as_bool()) == Some(true) { Ok(()) } else { Err(Failure::Hdmi) }
}
fn quote(s: &str) -> String { format!("'{}'",s.replace('\'',"'\\''")) }
fn arcade_bridge_command(command: &str) -> String {
    let encoded = command.bytes()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join("");

    format!("/usr/bin/python /media/developer/woodruff/firestick/arcade-search.py {encoded}")
}

fn adb(command: &str) -> Result<String, Failure> {
    let output = host(&arcade_bridge_command(command))
        .map_err(|_| Failure::ArcadeService)?;

    if output.lines().any(|line| line.trim() == "WOODRUFF_BRIDGE_ERROR") {
        return Err(Failure::ArcadeAdapter);
    }

    Ok(output)
}
fn core(system: &str) -> Option<&'static str> {
    Some(match system {
        "NES"=>"fceumm","SNES"=>"snes9x2010","GameBoy"|"GameBoyColor"=>"gambatte",
        "GameBoyAdvance"=>"mgba","MasterSystem"|"GameGear"|"MegaDrive"=>"genesis_plus_gx",
        "PS1"=>"pcsx_rearmed","N64"=>"parallel_n64","PSP"=>"ppsspp","NintendoDS"=>"desmume",
        "Dreamcast"=>"flycast","Saturn"=>"yabasanshiro",_=>return None,
    })
}
fn game(path: &str) -> Option<Item> {
    let (system,name) = path.strip_prefix(ROOT)?.split_once('/')?;
    if name.contains('/') || name.starts_with('.') || name.to_ascii_lowercase().starts_with("readme") || name.chars().any(char::is_control) { return None; }
    let (title,ext) = name.rsplit_once('.')?;
    if !matches!(ext.to_ascii_lowercase().as_str(),"nes"|"sfc"|"smc"|"gb"|"gbc"|"gba"|"md"|"gen"|"sms"|"gg"|"cue"|"chd"|"z64"|"n64"|"v64"|"nds"|"iso"|"cso"|"gdi") { return None; }
    Some(Item::new(6,title.replace('_'," "),system.into(),Action::Game {path:path.into(),core:core(system)?},String::new()))
}
type ArcadeCatalogue = Option<(Instant, Vec<Item>)>;
static ARCADE_CACHE: OnceLock<Mutex<ArcadeCatalogue>> = OnceLock::new();
fn arcade(q: &str) -> Result<Vec<Item>, Failure> {
    let mut cache = ARCADE_CACHE.get_or_init(|| Mutex::new(None)).lock().map_err(|_| Failure::Arcade)?;
    if cache.as_ref().is_none_or(|(at,_)| at.elapsed() >= Duration::from_secs(90)) {
        let list = adb(&format!("test -d {} || exit 1; for d in {}*; do [ -d \"$d\" ] || continue; for f in \"$d\"/*; do [ -f \"$f\" ] && printf '%s\\n' \"$f\"; done; done; printf 'WOODRUFF_SCAN_OK\\n'",quote(ROOT),quote(ROOT)))?;
        if !list.lines().any(|l| l.trim()=="WOODRUFF_SCAN_OK") { return Err(Failure::Arcade); }
        let all: Vec<_> = list.lines().filter_map(|l| game(l.trim_end_matches('\r'))).collect();
        *cache = Some((Instant::now(),all));
    }
    let q = q.to_lowercase();
    let all = &cache.as_ref().ok_or(Failure::Arcade)?.1;
    let mut rows: Vec<_> = all.iter().filter(|r| format!("{} {}",r.title,r.detail).to_lowercase().contains(&q)).cloned().collect();
    rows.sort_by_key(|r| r.title.to_lowercase());
    rows.truncate(MAX_ROWS);
    Ok(rows)
}
fn ally_uuid(s: &str) -> bool {
    s.len() == 36 && s.bytes().enumerate().all(|(i,b)| {
        if matches!(i,8|13|18|23) { b == b'-' } else { b.is_ascii_hexdigit() }
    })
}
fn ally_json(command: &str) -> Result<Value, Failure> {
    let output = host(command).map_err(|_| Failure::AllyOffline)?;
    if output.len() > LIMIT { return Err(Failure::AllyOffline); }
    serde_json::from_str(output.trim()).map_err(|_| Failure::AllyOffline)
}
fn ally_rows(value: &Value) -> Result<Vec<Item>, Failure> {
    if value.get("error").is_some() { return Err(Failure::AllyOffline); }
    let rows = value["results"].as_array().ok_or(Failure::AllyOffline)?;
    if rows.len() > 100 { return Err(Failure::AllyOffline); }
    Ok(rows.iter().filter_map(|row| {
        let gid = row["id"].as_str().filter(|s| ally_uuid(s))?.to_ascii_lowercase();
        let title = field(row,"title");
        if title.is_empty() { return None; }
        let installed = row["installed"].as_bool()?;
        let mut info: Vec<String> = row["platforms"].as_array().into_iter().flatten()
            .filter_map(Value::as_str).map(|s| s.chars().filter(|c| !c.is_control()).take(70).collect::<String>())
            .filter(|s| !s.is_empty()).take(2).collect();
        let source = field(row,"source");
        if info.is_empty() && !source.is_empty() { info.push(source); }
        if !installed { info.push("Not installed".into()); }
        else if row["running"].as_bool()==Some(true) || row["launching"].as_bool()==Some(true) {
            info.push("Active".into());
        }
        let poster=if row["artwork"].as_bool()==Some(true) { format!("ally-cover:{gid}") } else { String::new() };
        let action = if installed { Action::AllyGame { id: gid } } else { Action::AllyUnavailable };
        Some(Item::new(ALLY_CATEGORY,title,info.join(" · "),action,poster))
    }).collect())
}
fn ally_search_command(q: &str) -> String {
    format!("{ALLY_CURL} --get --data-urlencode {} {ALLY_BASE}/search",quote(&format!("q={q}")))
}
fn ally_search(q: &str) -> Result<Vec<Item>, Failure> {
    if q.is_empty() || q.chars().count() > 80 || q.chars().any(char::is_control) { return Err(Failure::Invalid); }
    ally_rows(&ally_json(&ally_search_command(q))?)
}
fn ally_platforms() -> Result<Vec<Item>, Failure> {
    let v = ally_json(&format!("{ALLY_CURL} {ALLY_BASE}/platforms"))?;
    let facets = v["facets"].as_array().ok_or(Failure::AllyOffline)?;
    if facets.len() > 500 { return Err(Failure::Invalid); }
    let mut rows = Vec::new();
    for f in facets {
        let key = f["key"].as_str().ok_or(Failure::Invalid)?;
        let title = field(f,"title");
        if key.chars().count()>160 || key.chars().any(char::is_control) || title.is_empty() { continue; }
        let total = f["count"].as_u64().ok_or(Failure::Invalid)?;
        let installed = f["installed"].as_u64().ok_or(Failure::Invalid)?;
        if total > 50000 || installed > total { return Err(Failure::Invalid); }
        rows.push(Item::new(ALLY_CATEGORY,title,format!("{installed} installed · {total} games"),
            Action::AllyPlatform { key: key.to_owned() },String::new()));
    }
    Ok(rows)
}
fn ally_library(key: &str, offset: usize) -> Result<(Vec<Item>,usize), Failure> {
    if key.chars().count()>160 || key.chars().any(char::is_control) || offset>50000 { return Err(Failure::Invalid); }
    let v = ally_json(&format!("{ALLY_CURL} --get --data-urlencode {} --data-urlencode {} {ALLY_BASE}/library",
        quote(&format!("key={key}")),quote(&format!("offset={offset}"))))?;
    let total = v["total"].as_u64().filter(|x| *x<=50000).ok_or(Failure::Invalid)? as usize;
    if v["offset"].as_u64()!=Some(offset as u64) { return Err(Failure::Invalid); }
    let rows=ally_rows(&v)?;
    if rows.len()>24 { return Err(Failure::Invalid); }
    Ok((rows,total))
}
fn hdmi_ally() -> Result<(), Failure> {
    let switched = host("/usr/bin/luna-send -n 1 -w 5000 luna://com.webos.applicationManager/launch '{\"id\":\"com.webos.app.hdmi3\"}'");
    if switched.ok().and_then(|s| serde_json::from_str::<Value>(s.trim()).ok())
        .and_then(|v| v["returnValue"].as_bool()) == Some(true) { return Ok(()); }
    // Some webOS builds switch inputs before returning the launch reply.
    // Check the foreground input instead of assuming a blank reply is success.
    let current = host("/usr/bin/luna-send -n 1 -w 5000 luna://com.webos.applicationManager/getForegroundAppInfo '{}'").map_err(|_| Failure::AllyHdmi)?;
    let current: Value = serde_json::from_str(current.trim()).map_err(|_| Failure::AllyHdmi)?;
    if current["appId"].as_str()==Some("com.webos.app.hdmi3") || current["id"].as_str()==Some("com.webos.app.hdmi3") {
        Ok(())
    } else { Err(Failure::AllyHdmi) }
}
fn ally_launch(gid: &str) -> Result<(), Failure> {
    if !ally_uuid(gid) { return Err(Failure::AllyLaunch); }
    // A POST is never retried: an ambiguous response can still mean a launch occurred.
    let state = ally_json(&format!("{ALLY_CURL} {ALLY_BASE}/state"))?;
    let endpoint = if state["version"].as_u64().unwrap_or(0)>=3 { "switch" } else { "launch" };
    let queued = ally_json(&format!("{ALLY_CURL} --request POST {ALLY_BASE}/{endpoint}/{gid}"))
        .map_err(|_| Failure::AllyUnconfirmed)?;
    if queued["error"].as_str()==Some("switch requires manual close") { return Err(Failure::AllySwitchBlocked); }
    if queued.get("error").is_some() { return Err(Failure::AllyLaunch); }
    let request = queued["request"].as_str().filter(|s| ally_uuid(s)).ok_or(Failure::AllyUnconfirmed)?;
    let deadline = Instant::now() + Duration::from_secs(100);
    let mut started = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(750));
        let result = ally_json(&format!("{ALLY_CURL} {ALLY_BASE}/request/{request}"))
            .map_err(|_| Failure::AllyUnconfirmed)?;
        if result["request"].as_str() != Some(request) { return Err(Failure::AllyUnconfirmed); }
        match result["state"].as_str() {
            Some("pending" | "accepted" | "switching") => {},
            Some("switchblocked") => return Err(Failure::AllySwitchBlocked),
            Some("started") => {
                started = true;
                // The upgraded bridge can report foreground focus separately.
                if result["focus"].as_str()!=Some("pending") { return hdmi_ally(); }
            }
            Some("busy" | "rejected" | "cancelled" | "error" | "stopped") => return Err(Failure::AllyLaunch),
            _ => return Err(Failure::AllyUnconfirmed),
        }
    }
    if started { hdmi_ally() } else { Err(Failure::AllyUnconfirmed) }
}
fn wait_for_player(code: &IptvAuth, before: &Value, expected: Option<&str>) -> Result<(), Failure> {
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(650));
        let current = api(code,"state",&[])?;
        let current_title = current["t"].as_str().unwrap_or("");
        let previous_title = before["t"].as_str().unwrap_or("");
        let matches_expected = expected.is_some_and(|title| !title.is_empty()
            && current_title.to_lowercase().contains(&title.to_lowercase()));
        if current["a"].as_bool() == Some(true) && current["pl"].as_bool() == Some(true)
            && !current_title.is_empty()
            && (matches_expected || before["a"].as_bool() != Some(true) || current_title != previous_title) { return Ok(()); }
    }
    Err(Failure::Launch)
}
fn launch(code: &IptvAuth, action: Action, expected: Option<&str>) -> Result<(), Failure> {
    match action {
        Action::Play {id,season,episode} => {
            let before = api(code,"state",&[])?;
            let result = api(code,"play",&[("id",&id),("s",&season.to_string()),("e",&episode.to_string())])?;
            if result["ok"].as_bool()!=Some(true) { return Err(Failure::Launch); }
            wait_for_player(code,&before,expected)?;
        }
        Action::Sport(key) => {
            let before = api(code,"state",&[])?;
            let result = api(code,"swatch",&[("k",&key)])?;
            if result["ok"].as_bool()!=Some(true) || result["ch"].as_str().is_none_or(str::is_empty) { return Err(Failure::Launch); }
            wait_for_player(code,&before,result["ch"].as_str())?;
        }
        Action::AllyGame {id} => return ally_launch(&id),
        Action::Game {path,core} => {
            if !matches!(game(&path).map(|g|g.action),Some(Action::Game {core:c,..}) if c==core) { return Err(Failure::Launch); }
            let command = format!("test -f {} && am start -W -n {RA}/com.retroarch.browser.retroactivity.RetroActivityFuture --es ROM {} --es LIBRETRO /data/user/0/{RA}/cores/{core}_libretro_android.so --es CONFIGFILE /storage/emulated/0/Android/data/{RA}/files/retroarch.cfg",quote(&path),quote(&path));
            let out = adb(&command)?;
            if !out.lines().any(|l|l.trim()=="Status: ok") || out.contains("Error:") || out.contains("Exception") { return Err(Failure::Launch); }
        }
        _ => return Err(Failure::Launch),
    }
    hdmi()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test] fn trusted_signature_binds_unicode_params_and_endpoint() {
        use ring::signature::{KeyPair, UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};
        let rng = ring::rand::SystemRandom::new();
        let doc = ring::signature::EcdsaKeyPair::generate_pkcs8(&ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,&rng).unwrap();
        let pair = tv_key_pair(doc.as_ref()).unwrap();
        let msg = signing_message("nonce","search",&[("q","é 猫"),("a","1")]);
        assert_eq!(msg, "woodruff-ipvio-v1\nnonce\nsearch\n1:a1:11:q6:é 猫".as_bytes());
        let sig = pair.sign(&rng,&msg).unwrap();
        let verifier = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1,pair.public_key().as_ref());
        assert!(verifier.verify(&msg,sig.as_ref()).is_ok());
        assert!(verifier.verify(&signing_message("nonce","play",&[("q","é 猫"),("a","1")]),sig.as_ref()).is_err());
    }
    #[test] fn ally_results_are_isolated_and_validate_ids() {
        let id = "1e0b2b26-3f69-443e-89db-109f98df87f1";
        let response = json!({"results":[
            {"id":id,"title":"Bowling","installed":true,"platforms":["Nintendo Game Boy Color"]},
            {"id":"21a70d17-d2c9-4019-89db-c8234d4959c4","title":"Mario Kart","installed":false,"platforms":["Nintendo Switch"]},
            {"id":"bad; command","title":"Invalid","installed":true}
        ]});
        let rows = ally_rows(&response).unwrap();
        assert_eq!(rows.len(),2);
        assert!(rows.iter().all(|r| r.category == ALLY_CATEGORY));
        assert!(matches!(&rows[0].action,Action::AllyGame { id: value } if value==id));
        assert!(matches!(&rows[1].action,Action::AllyUnavailable));
        assert!(rows[1].detail.contains("Not installed"));
        let art=ally_rows(&json!({"results":[{"id":id,"title":"Cover test","installed":true,"artwork":true}]})).unwrap();
        assert_eq!(art[0].poster,format!("ally-cover:{id}"));
        assert!(ally_rows(&json!({"error":"pairing required"})).is_err());
        assert!(!ally_uuid("1e0b2b26-3f69-443e-89db-109f98df87f!"));
        assert!(ally_search_command("a'b;$(id)").contains(&quote("q=a'b;$(id)")));
    }
    #[test] fn arcade_hub_routes_icon_and_keeps_legacy_option() {
        use crate::state::{State, Target, Overlay};
        let mut state=State::new(crate::model::Preferences::default());
        state.focus=Target::DockApp("com.woodruff.arcade".into());
        state.activate();
        assert!(matches!(state.overlay, Some(Overlay::UniversalSearch)));
        assert!(state.universal.arcade_mode);
        state.universal.dismiss();
        state.universal.rows=vec![
            Item::new(6,"Fire Stick Arcade".into(),String::new(),Action::LegacyArcade,String::new()),
            Item::new(7,"All Ally games".into(),String::new(),Action::AllyPlatform{key:"all".into()},String::new()),
        ];
        assert_eq!(state.universal.groups()[0],vec![1]);
        state.focus=Target::SearchItem(0);
        let effects=state.activate();
        assert!(matches!(effects.as_slice(), [crate::state::Effect::Launch(id)] if id=="com.woodruff.arcade"));
        assert!(state.overlay.is_none());
        assert_eq!(state.focus,Target::DockApp("com.woodruff.arcade".into()));
    }
    #[test] fn artwork_updates_by_key_without_stealing_search_channel() {
        let mut search = Search::default();
        let a = "https://example.invalid/a.jpg".to_owned();
        let b = "https://example.invalid/b.jpg".to_owned();
        search.rows = vec![Item::new(0,"A".into(),String::new(),play("a".into()),a.clone())];
        let art = Arc::new(Artwork { key:"widget-image:test".into(), pixels:image::RgbaImage::new(2,2), backdrop:[[0;3];2] });
        let (main_tx,main_rx) = mpsc::channel();
        search.rx = Some(main_rx);
        search.busy = true;
        let (art_tx,art_rx) = mpsc::channel();
        search.art_rx = Some(art_rx);
        search.art_attempted.insert(a.clone());
        search.art_attempted.insert(b.clone());
        main_tx.send(Reply::Partial(vec![Item::new(0,"B".into(),String::new(),play("b".into()),b.clone()), Item::new(0,"A".into(),String::new(),play("a".into()),a.clone())])).unwrap();
        art_tx.send(Reply::Poster(a.clone(),Some(art.clone()))).unwrap();
        search.poll(true,false);
        assert!(search.busy && search.rx.is_some());
        assert!(search.rows[0].artwork.is_none());
        assert!(search.rows[1].artwork.is_some());
        search.replace_rows(vec![Item::new(0,"A".into(),String::new(),play("a".into()),a)]);
        assert!(search.rows[0].artwork.is_some());
    }
    #[test] fn library_reply_queues_visible_artwork() {
        let mut search = Search::default();
        let (tx,rx) = mpsc::channel();
        search.rx = Some(rx); search.busy = true;
        let key = "invalid-test-poster".to_owned();
        tx.send(Reply::Library(vec![Item::new(7,"Game".into(),String::new(),Action::AllyUnavailable,key.clone())],0,1)).unwrap();
        search.poll(true,false);
        assert!(search.art_attempted.contains(&key));
        assert!(!search.busy);
    }
    #[test] fn endpoint_shapes() {
        let v=json!({"m":[{"id":"a","t":"Movie","p":"https://example.invalid/a.jpg"}],"s":[{"id":"b","t":"Series"}],"l":[{"id":"c","t":"Channel","np":"News"}]});
        assert!(matches!(&media(&v,0).unwrap()[0].action,Action::Play{..}));
        assert!(matches!(&media(&v,1).unwrap()[0].action,Action::Series(_)));
        assert_eq!(media(&v,2).unwrap()[0].detail,"Now · News");
        assert!(media(&json!({"m":{}}),0).is_err());
        assert_eq!(episodes(&json!([{"s":2,"n":1,"t":"One"},{"s":1,"n":3,"t":"Three"}]),"b").unwrap()[0].title,"S01 E03 · Three");
    }
    #[test] fn opening_search_isolated_from_home() {
        use crate::state::{Overlay, State, Target};
        let mut state = State::new(crate::model::Preferences::default());
        state.focus = Target::UniversalSearch;
        state.activate();
        assert!(matches!(state.overlay, Some(Overlay::UniversalSearch)));
        assert_eq!(state.focus, Target::SearchQuery);
        state.activate();
        assert_eq!(state.universal.keyboard, Some(Keyboard::Query));
        state.back();
        assert!(state.universal.keyboard.is_none());
        state.back();
        assert!(state.overlay.is_none());
        assert_eq!(state.focus, Target::UniversalSearch);
    }
    #[test] fn arcade_bridge_encodes_shell_input() {
        assert_eq!(
            arcade_bridge_command("a'b"),
            "/usr/bin/python /media/developer/woodruff/firestick/arcade-search.py 612762"
        );
    }

    #[test] fn mixed_results_scroll_and_preserve_action_type() {
        let mut search = Search::default();
        for n in 0..7 {
            search.rows.push(Item::new(0,format!("Movie {n}"),String::new(),play(format!("m{n}")),String::new()));
        }
        search.rows.push(Item::new(1,"Series".into(),String::new(),Action::Series("s".into()),String::new()));
        search.rows.push(game(&format!("{ROOT}SNES/Example.sfc")).unwrap());
        assert_eq!(search.groups(),vec![vec![0,1,2,3,4,5,6],vec![7],vec![8]]);
        assert_eq!(search.preview(),vec![0,7,8]);
        assert_eq!(search.window(),vec![vec![0,1,2,3],vec![7]]);
        assert_eq!(search.move_horizontal(3,true),Some(4));
        assert_eq!(search.window()[0],vec![1,2,3,4]);
        assert_eq!(search.move_horizontal(4,true),Some(5));
        assert_eq!(search.move_horizontal(5,true),Some(6));
        assert_eq!(search.move_horizontal(6,true),None);
        assert_eq!(search.window()[0],vec![3,4,5,6]);
        assert_eq!(search.move_result(6,true),Some(7));
        assert_eq!(search.move_result(7,true),Some(8));
        assert_eq!(search.page,1);
        assert!(matches!(&search.rows[8].action,Action::Game { .. }));
        assert_eq!(search.move_result(8,false),Some(7));
        assert_eq!(search.move_result(7,false),Some(3));
        assert_eq!(search.window()[0],vec![3,4,5,6]);
        assert_eq!(search.move_horizontal(3,false),Some(2));
        assert_eq!(search.window()[0],vec![2,3,4,5]);
        // A new query must not start halfway through a category.
        search.queue_query("new".into());
        assert_eq!(search.page,0);
        assert_eq!(search.offsets,[0; CATEGORIES.len()]);
    }
    #[test] fn remote_dpad_scrolls_each_rail_without_crossing_edges() {
        use crate::state::{Direction, Overlay, State, Target};
        let mut state = State::new(crate::model::Preferences::default());
        state.overlay = Some(Overlay::UniversalSearch);
        for category in 0..=1 {
            for n in 0..6 {
                state.universal.rows.push(Item::new(category,format!("Result {n}"),String::new(),
                    play(format!("{category}-{n}")),String::new()));
            }
        }
        state.focus = Target::SearchItem(3);
        state.direction(Direction::Right,&[]);
        assert_eq!(state.focus,Target::SearchItem(4));
        assert_eq!(state.universal.window()[0],vec![1,2,3,4]);
        state.direction(Direction::Right,&[]);
        state.direction(Direction::Right,&[]);
        assert_eq!(state.focus,Target::SearchItem(5));
        state.direction(Direction::Down,&[]);
        assert_eq!(state.focus,Target::SearchItem(9));
        state.direction(Direction::Right,&[]);
        assert_eq!(state.focus,Target::SearchItem(10));
        assert_eq!(state.universal.window()[1],vec![7,8,9,10]);
        state.direction(Direction::Up,&[]);
        assert_eq!(state.focus,Target::SearchItem(5));
        assert_eq!(state.universal.window()[0],vec![2,3,4,5]);
        state.direction(Direction::Left,&[]);
        assert_eq!(state.focus,Target::SearchItem(4));
    }
    #[test] fn episode_rail_resets_on_season_change_and_restores_search() {
        let mut search = Search::default();
        for n in 0..6 {
            search.rows.push(Item::new(1,format!("Series {n}"),String::new(),Action::Series(n.to_string()),String::new()));
        }
        assert!(search.ensure_visible(5));
        search.previous_page = search.page;
        search.previous_offsets = search.offsets;
        search.previous_rows = std::mem::take(&mut search.rows);
        search.detail = Some("Series 5".into());
        search.reset_scroll();
        for season in 1..=2 {
            for episode in 1..=6 {
                search.rows.push(Item::new(1,format!("Episode {episode}"),String::new(),
                    Action::Play { id: "series".into(), season, episode },String::new()));
            }
        }
        search.set_season(1);
        assert_eq!(search.groups(),vec![vec![0,1,2,3,4,5]]);
        assert_eq!(search.move_horizontal(3,true),Some(4));
        assert_eq!(search.window()[0],vec![1,2,3,4]);
        search.set_season(2);
        assert_eq!(search.window()[0],vec![6,7,8,9]);
        assert!(search.back());
        assert_eq!(search.window()[0],vec![2,3,4,5]);
    }
    #[test] fn typed_query_debounces_and_clear_discards_results() {
        let mut search = Search::default();
        search.edit(Keyboard::Query);
        assert!(!search.key(0));
        assert_eq!(search.query,crate::state::KEYS[0]);
        assert!(search.pending_query.is_some());
        assert!(!search.busy);
        search.clear_query();
        assert!(search.query.is_empty());
        assert!(search.draft.is_empty());
        assert!(search.pending_query.is_none());
        assert!(search.rows.is_empty());
    }
    #[test] fn stale_results_cannot_replace_newer_input() {
        let mut search = Search::default();
        search.query = "old".into();
        let (tx,rx) = mpsc::channel();
        search.rx = Some(rx);
        search.busy = true;
        search.queue_query("new".into());
        let old = Item::new(0,"Old result".into(),String::new(),play("old".into()),String::new());
        tx.send(Reply::Partial(vec![old.clone()])).ok().unwrap();
        tx.send(Reply::Rows(vec![old],"1 result".into(),None)).ok().unwrap();
        search.poll(false,false);
        assert!(search.rows.is_empty());
        assert_eq!(search.query,"new");
        assert!(search.pending_query.is_some());
        assert!(!search.busy);
    }
    #[test] fn sport_and_arcade() {
        let v=json!({"g":[{"k":"1","h":"A","a":"B","st":1,"w":true},{"k":"2","h":"A","a":"C","st":2,"w":true}]});
        assert_eq!(sports(&v,"A").unwrap().len(),1);
        assert!(game(&format!("{ROOT}SNES/Example.sfc")).is_some());
        assert!(game(&format!("{ROOT}SNES/sub/Example.sfc")).is_none());
        assert!(game(&format!("{ROOT}Unknown/Example.sfc")).is_none());
        assert_eq!(quote("a'b"),"'a'\\''b'");
    }
}

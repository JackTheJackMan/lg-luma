//! Woodruff Home Universal Search. No credentials or catalogue are written to disk.
use serde_json::Value;
use std::{io::Read, sync::{Arc, mpsc}, time::{Duration, Instant}};
use crate::app_artwork::Artwork;

pub const CATEGORIES: [&str; 7] = ["Movies", "Series", "Live TV", "On now", "Upcoming", "Sport", "Arcade"];
pub const PAGE_SIZE: usize = 6;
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
    Unavailable,
}
#[derive(Clone)]
pub struct Item {
    pub title: String,
    pub detail: String,
    pub action: Action,
    poster: String,
    pub artwork: Option<Arc<Artwork>>,
}
impl Item {
    fn new(title: String, detail: String, action: Action, poster: String) -> Self {
        Self { title, detail, action, poster, artwork: None }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keyboard { Query, Pair }
#[derive(Clone)]
enum Job { Pair, Search(usize, String), Episodes(String), Play(Action, Option<String>), Artwork(Vec<(usize, String)>) }
enum Reply { Rows(Vec<Item>, String), Poster(usize, Option<Arc<Artwork>>), Finished, Paired, Error(Failure), Launched }
#[derive(Clone, Copy)]
#[derive(Debug)]
enum Failure { Pair, Locked, Offline, Loading, Invalid, Arcade, ArcadeService, ArcadeAdapter, Launch, Hdmi }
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
        }
    }
}

pub struct Search {
    pub query: String,
    pub draft: String,
    code: String,
    verified: bool,
    pub keyboard: Option<Keyboard>,
    pub category: usize,
    pub rows: Vec<Item>,
    pub page: usize,
    pub detail: Option<String>,
    previous_rows: Vec<Item>,
    pub season: Option<u64>,
    pub confirm: Option<Item>,
    pub busy: bool,
    pub launching: bool,
    pub status: String,
    rx: Option<mpsc::Receiver<Reply>>,
    refreshed: Instant,
    retry_after: Option<Instant>,
}
impl Default for Search {
    fn default() -> Self {
        Self { query: String::new(), draft: String::new(), code: String::new(), verified: false,
            keyboard: None, category: 0, rows: vec![], page: 0, detail: None,
            previous_rows: vec![], season: None, confirm: None, busy: false, launching: false,
            status: String::new(), rx: None, refreshed: Instant::now(), retry_after: None }
    }
}
impl Search {
    pub fn edit(&mut self, field: Keyboard) {
        self.keyboard = Some(field);
        self.draft = if field == Keyboard::Query { self.query.clone() } else { String::new() };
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
                    self.verified = false;
                } else {
                    self.query = std::mem::take(&mut self.draft).trim().to_owned();
                }
                self.keyboard = None;
                if field == Keyboard::Pair { self.start(Job::Pair); }
                else { self.search(); }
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
        false
    }
    pub fn paired(&self) -> bool { self.verified }
    pub fn set_category(&mut self, category: usize) {
        if category < CATEGORIES.len() && !self.busy && !self.launching {
            self.category = category;
            self.search();
        }
    }
    pub fn search(&mut self) {
        if self.launching || self.busy { return; }
        self.detail = None;
        self.previous_rows.clear();
        self.season = None;
        self.confirm = None;
        self.rows.clear();
        self.page = 0;
        self.rx = None;
        self.busy = false;
        if self.category != 6 && !self.verified {
            if !self.code.is_empty() { self.start(Job::Pair); }
            else { self.status = "Pair with IPVIO to search your subscription. Arcade works independently.".into(); }
            return;
        }
        if self.category != 5 && self.category != 6 && self.query.is_empty() {
            self.status = "Enter a title, channel or programme to search.".into();
            return;
        }
        self.start(Job::Search(self.category, self.query.clone()));
    }
    pub fn select(&mut self, index: usize) {
        if self.busy || self.launching { return; }
        let Some(item) = self.rows.get(index).cloned() else { return; };
        match &item.action {
            Action::Series(id) => {
                self.detail = Some(item.title.clone());
                self.previous_rows = std::mem::take(&mut self.rows);
                self.season = None;
                self.page = 0;
                self.start(Job::Episodes(id.clone()));
            }
            Action::Unavailable => self.status = "No matching broadcast channel is available.".into(),
            _ => self.confirm = Some(item),
        }
    }
    pub fn confirm_launch(&mut self) {
        if self.launching { return; }
        if let Some(item) = self.confirm.take() {
            let expected = match self.category {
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
        if self.keyboard.take().is_some() { self.draft.clear(); return true; }
        if self.confirm.take().is_some() { return true; }
        if self.detail.take().is_some() {
            self.rx = None;
            self.busy = false;
            self.rows = std::mem::take(&mut self.previous_rows);
            self.season = None;
            self.page = 0;
            self.status.clear();
            return true;
        }
        self.rx = None;
        self.busy = false;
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
    pub fn change_page(&mut self, delta: i32) {
        let last = self.visible().len().saturating_sub(1) / PAGE_SIZE;
        let next = (self.page as i32 + delta).clamp(0, last as i32) as usize;
        if next != self.page {
            self.page = next;
            let posters: Vec<_> = self.visible().into_iter().skip(self.page * PAGE_SIZE).take(PAGE_SIZE)
                .filter_map(|i| { let row = &self.rows[i]; (!row.poster.is_empty() && row.artwork.is_none()).then(||(i,row.poster.clone())) }).collect();
            if !posters.is_empty() {
                let (tx,rx) = mpsc::channel();
                self.rx = Some(rx);
                let _ = std::thread::Builder::new().name("woodruff-artwork".into()).spawn(move || {
                    run(Job::Artwork(posters),"",tx);
                });
            }
        }
    }
    pub fn dismiss(&mut self) {
        if self.launching { return; }
        self.keyboard = None;
        self.draft.clear();
        self.confirm = None;
        self.rx = None;
        self.busy = false;
    }
    fn start(&mut self, job: Job) {
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = true;
        self.launching = matches!(&job, Job::Play(..));
        self.status = if self.launching { "Starting on Firestick…" } else { "Searching…" }.into();
        self.refreshed = Instant::now();
        let code = self.code.clone();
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
                    if self.busy { self.busy = false; self.launching = false; self.status = "Request ended. Retry.".into(); dirty = true; }
                    break;
                }
            };
            dirty = true;
            match reply {
                Reply::Rows(rows, status) => {
                    self.rows = rows;
                    self.status = status;
                    self.busy = false;
                    if self.detail.is_some() { self.season = self.seasons().first().copied(); }
                }
                Reply::Poster(i, artwork) => if let Some(row) = self.rows.get_mut(i) { row.artwork = artwork; },
                Reply::Finished => { self.rx = None; self.busy = false; }
                Reply::Paired => {
                    self.rx = None; self.busy = false; self.verified = true;
                    if open { self.search(); }
                }
                Reply::Launched => { self.rx = None; self.busy = false; self.launching = false; self.status.clear(); close = true; }
                Reply::Error(error) => {
                    self.rx = None; self.busy = false; self.launching = false;
                    if matches!(error, Failure::Pair | Failure::Locked) { self.code.clear(); self.verified = false; }
                    if matches!(error, Failure::Locked) { self.retry_after = Some(Instant::now() + Duration::from_secs(60)); }
                    self.status = error.message().into();
                }
            }
        }
        if open && safe_refresh && self.rx.is_none() && !self.busy && self.keyboard.is_none()
            && self.detail.is_none() && self.confirm.is_none()
            && self.refreshed.elapsed() >= Duration::from_secs(90)
            && (self.category == 6 || (self.paired() && (self.category == 5 || !self.query.is_empty()))) {
            // Never replace a result while the user is focused on it.
            self.search();
            dirty = true;
        }
        (dirty, close)
    }
}

fn agent(seconds: u64) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(seconds)))
        .max_redirects(0).proxy(None).http_status_as_error(false).build().new_agent()
}
fn api(code: &str, endpoint: &str, params: &[(&str, &str)]) -> Result<Value, Failure> {
    if code.len() != 4 || !code.bytes().all(|b| b.is_ascii_digit()) { return Err(Failure::Pair); }
    let agent = agent(if endpoint == "state" { 3 } else { 15 });
    let mut request = agent.get(format!("{BASE}/api/{endpoint}")).query("code", code).header("Accept", "application/json");
    for &(k,v) in params { request = request.query(k,v); }
    let mut response = request.call().map_err(|_| Failure::Offline)?;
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
        Some(Item::new(title,detail,action,poster))
    }).collect())
}
fn programmes(v: &Value) -> Result<Vec<Item>, Failure> {
    Ok(array(v)?.iter().take(MAX_ROWS).filter_map(|x| {
        let id = id(x,"id")?;
        let title = field(x,"t");
        let s = x["s"].as_u64()?;
        let e = x["e"].as_u64()?;
        if title.is_empty() || e <= s || e <= crate::state::unix_now() { return None; }
        Some(Item::new(title,format!("{} · {} – {}",field(x,"c"),time_label(s),time_label(e)),play(id),String::new()))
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
        Some(Item::new(title,detail,if watch { Action::Sport(key) } else { Action::Unavailable },String::new()))
    }).collect())
}
fn episodes(v: &Value, series: &str) -> Result<Vec<Item>, Failure> {
    let mut rows: Vec<_> = array(v)?.iter().take(MAX_ROWS).filter_map(|x| {
        let s = x["s"].as_u64()?;
        let e = x["n"].as_u64()?;
        let title = field(x,"t");
        Some(Item::new(format!("S{s:02} E{e:02} · {title}"),format!("Season {s} · Episode {e}"),
            Action::Play { id: series.into(), season: s, episode: e },String::new()))
    }).collect();
    rows.sort_by_key(|r| match &r.action { Action::Play { season, episode, .. } => (*season,*episode), _ => (0,0) });
    Ok(rows)
}

fn poster(url: &str) -> Option<Arc<Artwork>> {
    // No pairing code is ever attached to an artwork request, and redirects are disabled.
    let uri: ureq::http::Uri = url.parse().ok()?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.authority()?.as_str().contains('@') { return None; }
    let mut response = agent(4).get(url).call().ok()?;
    if !response.status().is_success() { return None; }
    let mut bytes = vec![];
    response.body_mut().as_reader().take(LIMIT as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > LIMIT { return None; }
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

fn run(job: Job, code: &str, tx: mpsc::Sender<Reply>) {
    let result = match job {
        Job::Pair => {
            let result = api(code,"state",&[]).and_then(|v| {
                if v["a"].is_boolean() && v["pl"].is_boolean() && v["t"].is_string() { Ok(()) } else { Err(Failure::Invalid) }
            });
            let _ = tx.send(match result { Ok(()) => Reply::Paired, Err(e) => Reply::Error(e) });
            return;
        }
        Job::Artwork(posters) => {
            for (i,url) in posters { if tx.send(Reply::Poster(i,poster(&url))).is_err() { return; } }
            let _ = tx.send(Reply::Finished);
            return;
        }
        Job::Play(action, expected) => {
            let r = launch(code, action, expected.as_deref());
            let _ = tx.send(match r { Ok(()) => Reply::Launched, Err(e) => Reply::Error(e) });
            return;
        }
        Job::Episodes(id) => api(code,"eps",&[("id",&id)]).and_then(|v| episodes(&v,&id)),
        Job::Search(c,q) => match c {
            0..=2 => api(code,"search",&[("q",&q)]).and_then(|v| media(&v,c)),
            3..=4 => api(code,"prog",&[("q",&q),("t",if c == 3 {"live"} else {"up"})]).and_then(|v| programmes(&v)),
            5 => api(code,"sport",&[("v","today")]).and_then(|v| sports(&v,&q)),
            6 => arcade(&q),
            _ => Err(Failure::Invalid),
        },
    };
    match result {
        Err(e) => { let _ = tx.send(Reply::Error(e)); }
        Ok(rows) => {
            let status = if rows.is_empty() { "No matching results.".into() } else { format!("{} results",rows.len()) };
            let posters: Vec<_> = rows.iter().enumerate().filter(|(_,r)| !r.poster.is_empty()).filter(|(i,_)| *i < PAGE_SIZE).map(|(i,r)|(i,r.poster.clone())).collect();
            if tx.send(Reply::Rows(rows,status)).is_err() { return; }
            for (i,url) in posters {
                if tx.send(Reply::Poster(i,poster(&url))).is_err() { return; }
            }
            let _ = tx.send(Reply::Finished);
        }
    }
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
    Some(Item::new(title.replace('_'," "),system.into(),Action::Game {path:path.into(),core:core(system)?},String::new()))
}
fn arcade(q: &str) -> Result<Vec<Item>, Failure> {
    let list = adb(&format!("test -d {} || exit 1; for d in {}*; do [ -d \"$d\" ] || continue; for f in \"$d\"/*; do [ -f \"$f\" ] && printf '%s\\n' \"$f\"; done; done; printf 'WOODRUFF_SCAN_OK\\n'",quote(ROOT),quote(ROOT)))?;
    if !list.lines().any(|l| l.trim()=="WOODRUFF_SCAN_OK") { return Err(Failure::Arcade); }
    let q = q.to_lowercase();
    let mut rows: Vec<_> = list.lines().filter_map(|l| game(l.trim_end_matches('\r'))).filter(|r| format!("{} {}",r.title,r.detail).to_lowercase().contains(&q)).take(MAX_ROWS).collect();
    rows.sort_by_key(|r| r.title.to_lowercase());
    Ok(rows)
}
fn wait_for_player(code: &str, before: &Value, expected: Option<&str>) -> Result<(), Failure> {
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
fn launch(code: &str, action: Action, expected: Option<&str>) -> Result<(), Failure> {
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

    #[test] fn sport_and_arcade() {
        let v=json!({"g":[{"k":"1","h":"A","a":"B","st":1,"w":true},{"k":"2","h":"A","a":"C","st":2,"w":true}]});
        assert_eq!(sports(&v,"A").unwrap().len(),1);
        assert!(game(&format!("{ROOT}SNES/Example.sfc")).is_some());
        assert!(game(&format!("{ROOT}SNES/sub/Example.sfc")).is_none());
        assert!(game(&format!("{ROOT}Unknown/Example.sfc")).is_none());
        assert_eq!(quote("a'b"),"'a'\\''b'");
    }
}

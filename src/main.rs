mod lock;
mod markdown;
mod registry;

use std::{
    collections::{BTreeMap, HashMap},
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use lock::{Lock, Package};
use ratatui::{
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Margin, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListState, Padding, Paragraph, Wrap},
    DefaultTerminal, Frame,
};
use registry::{Doc, Hit, Source};

const DEFAULT_DIR: &str = "/Applications/World of Warcraft/_forever_";

/// Client suffixes addons put on extra tocs: Name_Cata.toc, Name-Wrath.toc, ...
const FLAVORS: [&str; 11] =
    ["Forever", "Mainline", "Classic", "Vanilla", "TBC", "BCC", "Wrath", "WOTLKC", "Cata", "Mists", "Camelot"];

const KEYS: &str = "\
↑↓ jk      move            g G       first / last
/          filter list     esc       clear filter / quit
s          search GitHub, WoWInterface and CurseForge
i          install a zip from ~/Downloads
d          delete (moves to Trash)
f          fix a wrong folder name
t / T      track this / all untracked addons in the lock file
v          verify files against the lock file
S          sync: restore missing or changed addons from the lock file
ctrl+d/u   scroll the README preview
o          open folder in Finder
b          back up the AddOns folder
r          reload
q          quit";

#[derive(Default)]
struct Addon {
    dir: String,
    title: String,
    version: String,
    interface: String,
    author: String,
    deps: Vec<String>,
    notes: String,
    /// Why the client won't load this folder, if it won't.
    problem: Option<String>,
    /// The folder name WoW expects, when the current one is wrong.
    rename_to: Option<String>,
    /// False for folders that are in the lock file but not in AddOns.
    on_disk: bool,
    readme: Doc,
}

enum Mode {
    Browse,
    Filter,
    Help,
    ConfirmDelete,
    /// Packages to reinstall from the lock file.
    ConfirmSync(Vec<String>),
    PickZip(Vec<PathBuf>, ListState),
    Search { query: String, hits: Vec<Hit>, list: ListState, typing: bool },
}

struct App {
    addons_dir: PathBuf,
    lock_path: PathBuf,
    lock: Lock,
    /// Folder -> number of changed files, from the last verify.
    changed: BTreeMap<String, usize>,
    addons: Vec<Addon>,
    filter: String,
    /// Index into `visible()`, not into `addons`.
    list: ListState,
    mode: Mode,
    status: String,
    /// Search previews by `hit_key`; "Loading…" while a fetch runs.
    previews: HashMap<String, Doc>,
    preview_tx: mpsc::Sender<(String, Doc)>,
    preview_rx: mpsc::Receiver<(String, Doc)>,
    last_key: Instant,
    /// Preview scroll offset, and the item it belongs to (it resets when the item changes).
    scroll: (String, u16),
    /// Height of the visible preview, for half-page scrolling.
    page: u16,
}

impl App {
    fn visible(&self) -> Vec<usize> {
        let f = self.filter.to_lowercase();
        (0..self.addons.len())
            .filter(|&i| {
                let a = &self.addons[i];
                a.dir.to_lowercase().contains(&f) || a.title.to_lowercase().contains(&f)
            })
            .collect()
    }

    fn selected(&self) -> Option<&Addon> {
        let i = *self.visible().get(self.list.selected()?)?;
        self.addons.get(i)
    }

    /// Reloads from disk and selects `want` (default: the current addon), else keeps the row.
    /// Folders in the lock file that are gone from disk show up as problems.
    fn reload(&mut self, want: Option<String>) {
        let want = want.or_else(|| self.selected().map(|a| a.dir.clone()));
        let mut addons = load(&self.addons_dir);
        let on_disk: Vec<String> = addons.iter().map(|a| a.dir.clone()).collect();
        for p in self.lock.packages.values() {
            for f in p.folders.keys().filter(|f| !on_disk.contains(f)) {
                let fix = match p.url {
                    Some(_) => "Press S to restore it.",
                    None => "It can't be restored (no download link). Press d to drop it from the lock file.",
                };
                addons.push(Addon {
                    dir: f.clone(),
                    title: f.clone(),
                    version: shown(&p.version).to_string(),
                    problem: Some(format!("In the lock file but not on disk. {fix}")),
                    ..Default::default()
                });
            }
        }
        addons.sort_by_key(|a| a.dir.to_lowercase());
        self.addons = addons;
        let vis = self.visible();
        let found = want.and_then(|w| vis.iter().position(|&i| self.addons[i].dir == w));
        let row = self.list.selected().unwrap_or(0).min(vis.len().saturating_sub(1));
        self.list.select(Some(found.unwrap_or(row)));
    }

    fn installed(&self, name: &str) -> bool {
        self.addons.iter().any(|a| a.on_disk && a.dir.eq_ignore_ascii_case(name))
    }

    /// Required addons that aren't installed. Blizzard_* ship with the client.
    fn missing<'a>(&self, a: &'a Addon) -> Vec<&'a str> {
        a.deps
            .iter()
            .filter(|d| !d.starts_with("Blizzard_") && !self.installed(d))
            .map(String::as_str)
            .collect()
    }

    fn needed_by(&self, dir: &str) -> Vec<&str> {
        self.addons
            .iter()
            .filter(|a| a.deps.iter().any(|d| d.eq_ignore_ascii_case(dir)))
            .map(|a| a.dir.as_str())
            .collect()
    }

    fn broken(&self, a: &Addon) -> bool {
        a.problem.is_some() || !self.missing(a).is_empty()
    }

    fn untracked(&self, a: &Addon) -> bool {
        a.on_disk && self.lock.owner(&a.dir).is_none()
    }

    /// Call after setting the status, so a failed save is reported next to it.
    fn save_lock(&mut self) {
        if let Err(e) = self.lock.save(&self.lock_path) {
            self.status += &format!(" · lock file NOT saved: {e}");
        }
    }

    /// Installs a zip and records it in the lock (not saved yet).
    fn install_package(
        &mut self,
        zip: &Path,
        source: Source,
        id: String,
        version: Option<String>,
        url: Option<String>,
    ) -> io::Result<Vec<String>> {
        let names = install(zip, &self.addons_dir)?;
        let mut folders = BTreeMap::new();
        for n in &names {
            folders.insert(n.clone(), lock::hash_dir(&self.addons_dir.join(n))?);
            self.changed.remove(n);
        }
        let version = version.unwrap_or_else(|| field(&read_toc(&self.addons_dir.join(&names[0])), "Version"));
        self.lock.insert(names[0].clone(), Package { source, id, version, url, folders });
        Ok(names)
    }

    fn fetch_and_install(&mut self, url: String, source: Source, id: String, version: String) -> io::Result<Vec<String>> {
        let zip = env::temp_dir().join("addon-manager-download.zip");
        // CurseForge versions are the file's SHA-1, so the download can be checked against it.
        let sha1 = (source == Source::CurseForge && registry::is_sha(&version)).then_some(version.as_str());
        registry::download(&url, &zip, sha1)?;
        let res = self.install_package(&zip, source, id, Some(version), Some(url));
        let _ = fs::remove_file(&zip);
        res
    }

    /// Records folders that are already installed, with their current files as the baseline.
    fn track(&mut self, dirs: Vec<String>) -> io::Result<usize> {
        for d in &dirs {
            let path = self.addons_dir.join(d);
            let folders = BTreeMap::from([(d.clone(), lock::hash_dir(&path)?)]);
            let version = field(&read_toc(&path), "Version");
            self.lock.insert(d.clone(), Package { source: Source::Local, id: d.clone(), version, url: None, folders });
        }
        Ok(dirs.len())
    }

    /// Hashes every tracked folder and compares it with the lock file.
    fn verify(&mut self) -> io::Result<()> {
        self.changed.clear();
        for p in self.lock.packages.values() {
            for (f, files) in &p.folders {
                let dir = self.addons_dir.join(f);
                if dir.is_dir() {
                    let n = lock::diff(files, &lock::hash_dir(&dir)?);
                    if n > 0 {
                        self.changed.insert(f.clone(), n);
                    }
                }
            }
        }
        Ok(())
    }

    /// Collects finished previews, and starts one for the selected search hit once
    /// the cursor has rested a moment. Returns true if the screen needs a redraw.
    fn tick(&mut self) -> bool {
        let mut changed = false;
        while let Ok((key, text)) = self.preview_rx.try_recv() {
            self.previews.insert(key, text);
            changed = true;
        }
        let Mode::Search { hits, list, typing: false, .. } = &self.mode else { return changed };
        let Some(h) = list.selected().and_then(|i| hits.get(i)) else { return changed };
        let key = hit_key(h);
        if self.previews.contains_key(&key) || self.last_key.elapsed() < Duration::from_millis(300) {
            return changed;
        }
        self.previews.insert(key.clone(), Doc::Plain("Loading…".into()));
        let (tx, h) = (self.preview_tx.clone(), h.clone());
        thread::spawn(move || {
            let text = registry::readme(&h).unwrap_or_else(|e| Doc::Plain(format!("No preview: {e}")));
            let _ = tx.send((key, text));
        });
        true
    }

    /// Packages with a folder that is missing or changed (as of the last verify).
    fn out_of_sync(&self) -> Vec<String> {
        let off = |f: &String| !self.addons_dir.join(f).is_dir() || self.changed.contains_key(f);
        self.lock.packages.iter().filter(|(_, p)| p.folders.keys().any(off)).map(|(n, _)| n.clone()).collect()
    }
}

fn main() -> io::Result<()> {
    let root = env::args().nth(1).map(PathBuf::from).unwrap_or_else(|| DEFAULT_DIR.into());
    let addons_dir = root.join("Interface/AddOns");
    if !addons_dir.is_dir() {
        eprintln!("No AddOns folder at {}", addons_dir.display());
        eprintln!("Usage: addon-manager [WOW_DIR]   (default: {DEFAULT_DIR})");
        std::process::exit(1);
    }
    let lock_path = home().join(".config/addon-manager/addons.lock");
    let lock = Lock::load(&lock_path).unwrap_or_else(|e| {
        eprintln!("Can't read {}: {e}", lock_path.display());
        eprintln!("Fix the file or move it away. It was not changed.");
        std::process::exit(1);
    });
    let (preview_tx, preview_rx) = mpsc::channel();
    let mut app = App {
        previews: HashMap::new(),
        preview_tx,
        preview_rx,
        last_key: Instant::now(),
        scroll: (String::new(), 0),
        page: 0,
        addons_dir,
        lock_path,
        lock,
        changed: BTreeMap::new(),
        addons: vec![],
        filter: String::new(),
        list: ListState::default().with_selected(Some(0)),
        mode: Mode::Browse,
        status: String::new(),
    };
    app.reload(None);
    let mut terminal = ratatui::init();
    let res = run(&mut terminal, &mut app);
    ratatui::restore();
    res
}

fn run(terminal: &mut DefaultTerminal, app: &mut App) -> io::Result<()> {
    loop {
        terminal.draw(|f| draw(f, app))?;
        while !event::poll(Duration::from_millis(100))? {
            if app.tick() {
                terminal.draw(|f| draw(f, app))?;
            }
        }
        let Event::Key(k) = event::read()? else { continue };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        app.last_key = Instant::now();
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            let half = (app.page / 2).max(1);
            match k.code {
                KeyCode::Char('c') => return Ok(()),
                KeyCode::Char('d') => app.scroll.1 = app.scroll.1.saturating_add(half),
                KeyCode::Char('u') => app.scroll.1 = app.scroll.1.saturating_sub(half),
                _ => {}
            }
            continue; // never type ctrl+keys into a text field
        }
        // Shared list movement for every list.
        let nav = |st: &mut ListState| match k.code {
            KeyCode::Down => st.select_next(),
            KeyCode::Up => st.select_previous(),
            KeyCode::Home => st.select_first(),
            KeyCode::End => st.select_last(),
            KeyCode::PageDown => st.scroll_down_by(10),
            KeyCode::PageUp => st.scroll_up_by(10),
            _ => {}
        };
        match &mut app.mode {
            Mode::Browse => match k.code {
                KeyCode::Char('q') => return Ok(()),
                KeyCode::Esc if !app.filter.is_empty() => {
                    app.filter.clear();
                    app.reload(None);
                }
                KeyCode::Esc => return Ok(()),
                KeyCode::Char('j') => app.list.select_next(),
                KeyCode::Char('k') => app.list.select_previous(),
                KeyCode::Char('g') => app.list.select_first(),
                KeyCode::Char('G') => app.list.select_last(),
                KeyCode::Char('/') => app.mode = Mode::Filter,
                KeyCode::Char('?') => app.mode = Mode::Help,
                KeyCode::Char('s') => {
                    app.mode = Mode::Search { query: String::new(), hits: vec![], list: ListState::default(), typing: true }
                }
                KeyCode::Char('d') if app.selected().is_some() => app.mode = Mode::ConfirmDelete,
                KeyCode::Char('o') => {
                    let p = app.selected().map_or(app.addons_dir.clone(), |a| app.addons_dir.join(&a.dir));
                    if let Err(e) = sh(Command::new("open").arg(&p)) {
                        app.status = format!("Open failed: {e}");
                    }
                }
                KeyCode::Char('f') => {
                    if let Some((from, to)) = app.selected().and_then(|a| Some((a.dir.clone(), a.rename_to.clone()?))) {
                        let dest = app.addons_dir.join(&to);
                        if dest.exists() {
                            app.status = format!("Can't rename: {to} already exists");
                        } else {
                            match fs::rename(app.addons_dir.join(&from), dest) {
                                Ok(()) => {
                                    app.status = format!("Renamed {from} to {to}");
                                    app.lock.rename_folder(&from, &to);
                                    app.save_lock();
                                }
                                Err(e) => app.status = format!("Rename failed: {e}"),
                            }
                        }
                        app.reload(Some(to));
                    }
                }
                KeyCode::Char(c @ ('t' | 'T')) => {
                    let dirs: Vec<String> = match c {
                        't' => app.selected().filter(|a| app.untracked(a)).map(|a| a.dir.clone()).into_iter().collect(),
                        _ => app.addons.iter().filter(|a| app.untracked(a)).map(|a| a.dir.clone()).collect(),
                    };
                    if dirs.is_empty() {
                        app.status = "Nothing to track: already in the lock file".into();
                    } else {
                        app.status = format!("Tracking {} addons…", dirs.len());
                        terminal.draw(|f| draw(f, app))?;
                        match app.track(dirs) {
                            Ok(n) => {
                                app.status = format!("Tracked {n} addons in the lock file");
                                app.save_lock();
                            }
                            Err(e) => app.status = format!("Track failed: {e}"),
                        }
                    }
                }
                KeyCode::Char('v') => {
                    app.status = "Verifying files…".into();
                    terminal.draw(|f| draw(f, app))?;
                    app.status = match app.verify() {
                        Ok(()) if app.changed.is_empty() => "All tracked files match the lock file".into(),
                        Ok(()) => format!("Changed since install: {}", app.changed.keys().cloned().collect::<Vec<_>>().join(", ")),
                        Err(e) => format!("Verify failed: {e}"),
                    };
                }
                KeyCode::Char('S') => {
                    app.status = "Checking files…".into();
                    terminal.draw(|f| draw(f, app))?;
                    if let Err(e) = app.verify() {
                        app.status = format!("Verify failed: {e}");
                        continue;
                    }
                    let (ok, stuck): (Vec<String>, Vec<String>) =
                        app.out_of_sync().into_iter().partition(|n| app.lock.packages[n].url.is_some());
                    app.status = match stuck.len() {
                        0 => String::new(),
                        _ => format!("Can't restore (no download link): {}", stuck.join(", ")),
                    };
                    if !ok.is_empty() {
                        app.mode = Mode::ConfirmSync(ok);
                    } else if stuck.is_empty() {
                        app.status = "Everything matches the lock file".into();
                    }
                }
                KeyCode::Char('r') => {
                    app.reload(None);
                    app.status = "Reloaded".into();
                }
                KeyCode::Char('b') => {
                    app.status = "Backing up…".into();
                    terminal.draw(|f| draw(f, app))?;
                    app.status = match backup(&app.addons_dir) {
                        Ok(p) => format!("Backed up to {}", p.display()),
                        Err(e) => format!("Backup failed: {e}"),
                    }
                }
                KeyCode::Char('i') => {
                    let zips = download_zips();
                    if zips.is_empty() {
                        app.status = "No .zip files in ~/Downloads".into();
                    } else {
                        app.mode = Mode::PickZip(zips, ListState::default().with_selected(Some(0)));
                    }
                }
                _ => nav(&mut app.list),
            },
            Mode::Help => app.mode = Mode::Browse,
            Mode::Filter => {
                match k.code {
                    KeyCode::Enter => app.mode = Mode::Browse,
                    KeyCode::Esc => {
                        app.filter.clear();
                        app.mode = Mode::Browse;
                    }
                    KeyCode::Backspace => _ = app.filter.pop(),
                    KeyCode::Char(c) => app.filter.push(c),
                    _ => nav(&mut app.list),
                }
                if matches!(k.code, KeyCode::Backspace | KeyCode::Char(_)) {
                    app.list.select_first();
                }
            }
            Mode::ConfirmDelete => {
                if k.code == KeyCode::Char('y') {
                    if let Some((dir, on_disk)) = app.selected().map(|a| (a.dir.clone(), a.on_disk)) {
                        let res = if on_disk { trash(&app.addons_dir.join(&dir)) } else { Ok(()) };
                        match res {
                            Ok(()) => {
                                app.status =
                                    if on_disk { format!("Moved {dir} to Trash") } else { format!("Dropped {dir} from the lock file") };
                                if app.lock.owner(&dir).is_some() {
                                    app.lock.remove_folder(&dir);
                                    app.save_lock();
                                }
                            }
                            Err(e) => app.status = format!("Delete failed: {e}"),
                        }
                        app.reload(None);
                    }
                }
                app.mode = Mode::Browse;
            }
            Mode::ConfirmSync(names) => {
                let names = std::mem::take(names);
                app.mode = Mode::Browse;
                if k.code != KeyCode::Char('y') {
                    continue;
                }
                let (mut done, mut errs) = (vec![], vec![]);
                for name in names {
                    let Some(p) = app.lock.packages.get(&name).cloned() else { continue };
                    app.status = format!("Restoring {name} {}…", shown(&p.version));
                    terminal.draw(|f| draw(f, app))?;
                    match app.fetch_and_install(p.url.unwrap_or_default(), p.source, p.id, p.version) {
                        Ok(_) => done.push(name),
                        Err(e) => errs.push(format!("{name}: {e}")),
                    }
                }
                app.status = format!("Restored {}", if done.is_empty() { "nothing".into() } else { done.join(", ") });
                if !errs.is_empty() {
                    app.status += &format!(" · failed: {}", errs.join(" · "));
                }
                app.save_lock();
                app.reload(None);
            }
            Mode::PickZip(zips, st) => match k.code {
                KeyCode::Char('j') => st.select_next(),
                KeyCode::Char('k') => st.select_previous(),
                KeyCode::Enter => {
                    let zip = st.selected().and_then(|i| zips.get(i)).cloned();
                    app.mode = Mode::Browse;
                    if let Some(zip) = zip {
                        let file = zip.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        app.status = format!("Installing {file}…");
                        terminal.draw(|f| draw(f, app))?;
                        match app.install_package(&zip, Source::Zip, file, None, None) {
                            Ok(names) => {
                                app.status = format!("Installed {}", names.join(", "));
                                app.save_lock();
                                app.filter.clear();
                                app.reload(names.into_iter().next());
                            }
                            Err(e) => app.status = format!("Install failed: {e}"),
                        }
                    }
                }
                KeyCode::Esc | KeyCode::Char('q') => app.mode = Mode::Browse,
                _ => nav(st),
            },
            Mode::Search { query, hits, list, typing } => match (k.code, *typing) {
                (KeyCode::Esc, _) | (KeyCode::Char('q'), false) => app.mode = Mode::Browse,
                (KeyCode::Enter, true) if !query.trim().is_empty() => {
                    let q = query.trim().to_string();
                    app.status = format!("Searching for {q}…");
                    terminal.draw(|f| draw(f, app))?;
                    let (found, errs) = registry::search(&q);
                    app.status = format!("{} results", found.len());
                    if !errs.is_empty() {
                        app.status += &format!(" · {}", errs.join(" · "));
                    }
                    if let Mode::Search { hits, list, typing, .. } = &mut app.mode {
                        *typing = found.is_empty();
                        *hits = found;
                        list.select(Some(0));
                    }
                }
                (KeyCode::Backspace, true) => _ = query.pop(),
                (KeyCode::Char(c), true) => query.push(c),
                (KeyCode::Down, true) if !hits.is_empty() => *typing = false,
                (KeyCode::Char('/' | 's'), false) => *typing = true,
                (KeyCode::Char('j'), false) => list.select_next(),
                (KeyCode::Char('k'), false) => list.select_previous(),
                (KeyCode::Enter, false) => {
                    let Some(h) = list.selected().and_then(|i| hits.get(i)).cloned() else { continue };
                    app.mode = Mode::Browse;
                    app.status = format!("Downloading {} from {}…", h.name, h.source.label());
                    terminal.draw(|f| draw(f, app))?;
                    let res = registry::resolve(&h).and_then(|(url, v)| app.fetch_and_install(url, h.source, h.id.clone(), v));
                    match res {
                        Ok(names) => {
                            app.status = format!("Installed {} from {}", names.join(", "), h.source.label());
                            app.save_lock();
                            app.filter.clear();
                            app.reload(names.into_iter().next());
                        }
                        Err(e) => app.status = format!("Install of {} failed: {e}", h.name),
                    }
                }
                (_, false) => nav(list),
                _ => {}
            },
        }
    }
}

/// A box in the middle of `area`.
fn popup(area: Rect, w: u16, h: u16) -> Rect {
    area.inner(Margin::new(area.width / w, area.height / h))
}

/// Commit hashes are shown as their first 7 characters, like git does.
fn shown(version: &str) -> &str {
    if registry::is_sha(version) { &version[..7] } else { version }
}

fn short(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn doc_lines(doc: &Doc) -> Vec<Line<'static>> {
    match doc {
        Doc::None => vec![],
        Doc::Markdown(md) => markdown::render(md),
        Doc::Plain(text) => text.lines().map(|l| Line::from(l.to_string())).collect(),
    }
}

fn hit_key(h: &Hit) -> String {
    format!("{}:{}", h.source.label(), h.id)
}

fn row(k: &str, v: &str) -> Line<'static> {
    Line::from(format!("{k:<10} {}", if v.is_empty() { "-" } else { v }))
}

/// Draws scrollable text. The offset resets when `key` (the item shown) changes and
/// stops at the end of the text; `page` remembers the height for ctrl+d/u.
fn render_scrolled(f: &mut Frame, lines: Vec<Line<'static>>, area: Rect, key: &str, scroll: &mut (String, u16), page: &mut u16) {
    let p = Paragraph::new(lines).wrap(Wrap { trim: false });
    if scroll.0 != key {
        *scroll = (key.to_string(), 0);
    }
    let max = p.line_count(area.width).saturating_sub(area.height.into());
    scroll.1 = scroll.1.min(max.try_into().unwrap_or(u16::MAX));
    *page = area.height;
    f.render_widget(p.scroll((scroll.1, 0)), area);
}

fn hit_line(h: &Hit, lock: &Lock) -> Line<'static> {
    let (tag, pop) = match h.source {
        Source::GitHub => ("GH", format!("★{}", short(h.popularity))),
        Source::WoWInterface => ("WoWI", format!("↓{}", short(h.popularity))),
        _ => ("CF", format!("↓{}", short(h.popularity))),
    };
    let name = if h.source == Source::GitHub { h.id.clone() } else { format!("{} by {}", h.name, h.author) };
    let installed = lock.packages.values().find(|p| p.source == h.source && p.id == h.id);
    let installed = installed.map_or(String::new(), |p| format!("[installed {}] ", shown(&p.version)));
    Line::from(vec![
        format!("{tag:<5}").dim(),
        name.bold(),
        format!("  {pop} {}  ", shown(&h.version)).dim(),
        installed.green(),
    ])
}

fn draw(f: &mut Frame, app: &mut App) {
    let [main, bottom] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(f.area());
    let [left, right] = Layout::horizontal([Constraint::Percentage(40), Constraint::Fill(1)]).areas(main);

    let vis = app.visible();
    let items: Vec<Line> = vis
        .iter()
        .map(|&i| {
            let a = &app.addons[i];
            if app.broken(a) {
                Line::from(format!("{} !", a.dir)).red()
            } else if app.changed.contains_key(&a.dir) {
                Line::from(format!("{} ~", a.dir)).yellow()
            } else if app.untracked(a) {
                Line::from(a.dir.clone()).dim()
            } else {
                Line::from(a.dir.clone())
            }
        })
        .collect();
    let broken = app.addons.iter().filter(|a| app.broken(a)).count();
    let untracked = app.addons.iter().filter(|a| app.untracked(a)).count();
    let mut title = if vis.len() == app.addons.len() {
        format!(" AddOns ({}) ", app.addons.len())
    } else {
        format!(" AddOns ({}/{}) ", vis.len(), app.addons.len())
    };
    if broken > 0 {
        title += &format!("· {broken} need attention ");
    }
    if untracked > 0 {
        title += &format!("· {untracked} untracked ");
    }
    let mut block = Block::bordered().title(title);
    if !app.filter.is_empty() || matches!(app.mode, Mode::Filter) {
        let cursor = if matches!(app.mode, Mode::Filter) { "_" } else { "" };
        block = block.title_bottom(format!(" /{}{cursor} ", app.filter));
    }
    let list = List::new(items).block(block).highlight_style(Style::new().reversed()).highlight_symbol("> ");
    f.render_stateful_widget(list, left, &mut app.list);

    let key = app.selected().map(|a| a.dir.clone()).unwrap_or_default();
    let mut details_title = " Details ".to_string();
    let details: Vec<Line> = match app.selected() {
        Some(a) => {
            let mut lines = vec![Line::from(a.title.clone().bold()), Line::default()];
            if let Some(p) = &a.problem {
                lines.extend([Line::from(p.clone()).red(), Line::default()]);
            }
            if let Some(n) = app.changed.get(&a.dir) {
                lines.extend([Line::from(format!("{n} files changed since install. S restores them.")).yellow(), Line::default()]);
            }
            lines.extend([
                row("Folder", &a.dir),
                row("Version", &a.version),
                row("Interface", &a.interface),
                row("Author", &a.author),
            ]);
            match app.lock.owner(&a.dir) {
                Some(p) if p.source == Source::Local => lines.push(row("Source", "local, can't be restored")),
                Some(p) => lines.push(row("Source", &format!("{} {} @ {}", p.source.label(), p.id, shown(&p.version)))),
                None if a.on_disk => lines.push(Line::from(format!("{:<10} not in lock file (t tracks it)", "Source")).dim()),
                None => {}
            }
            let missing = app.missing(a);
            let mut req = vec![Span::raw(format!("{:<10} ", "Requires"))];
            if a.deps.is_empty() {
                req.push("-".into());
            }
            for (n, d) in a.deps.iter().enumerate() {
                let sep = if n == 0 { "" } else { ", " };
                req.push(sep.into());
                req.push(if missing.contains(&d.as_str()) { format!("{d} (missing)").red() } else { d.clone().into() });
            }
            lines.push(Line::from(req));
            lines.push(row("Needed by", &app.needed_by(&a.dir).join(", ")));
            lines.extend([Line::default(), Line::from(a.notes.clone())]);
            if a.readme != Doc::None {
                details_title = " Details · ctrl+d/u scroll ".into();
                lines.extend([Line::default(), Line::from("── README ──").dim(), Line::default()]);
                lines.extend(doc_lines(&a.readme));
            }
            lines
        }
        None => vec![Line::from("No addons match.").dim()],
    };
    let block = Block::bordered().title(details_title);
    let inner = block.inner(right);
    f.render_widget(block, right);
    // Under the search popup, the details keep their own scroll out of the way.
    if matches!(app.mode, Mode::Search { .. }) {
        render_scrolled(f, details, inner, &key, &mut (key.clone(), 0), &mut 0);
    } else {
        render_scrolled(f, details, inner, &key, &mut app.scroll, &mut app.page);
    }

    let help = match &mut app.mode {
        Mode::Browse => "s search · i install zip · d delete · / filter · ? all keys · q quit".into(),
        Mode::Help => {
            let area = popup(main, 8, 6);
            f.render_widget(Clear, area);
            f.render_widget(Paragraph::new(KEYS).block(Block::bordered().title(" Keys ")), area);
            "any key closes".into()
        }
        Mode::Filter => "type to filter · ↑↓ move · enter keep · esc clear".into(),
        Mode::ConfirmDelete => {
            let dir = app.selected().map_or("", |a| &a.dir);
            let users = app.needed_by(dir);
            let warn = if users.is_empty() { String::new() } else { format!(" {} need it!", users.join(", ")) };
            format!("Move {dir} to Trash?{warn} y/n")
        }
        Mode::ConfirmSync(names) => {
            format!("Reinstall {} from the lock file? Current files go to Trash. y/n", names.join(", "))
        }
        Mode::PickZip(zips, st) => {
            let area = popup(main, 6, 6);
            let list = List::new(zips.iter().map(|p| p.file_name().unwrap_or_default().to_string_lossy()))
                .block(Block::bordered().title(" Install from ~/Downloads (newest first) "))
                .highlight_style(Style::new().reversed())
                .highlight_symbol("> ");
            f.render_widget(Clear, area);
            f.render_stateful_widget(list, area, st);
            "↑↓ pick · enter install · esc cancel".into()
        }
        Mode::Search { query, hits, list, typing } => {
            let area = popup(f.area(), 30, 12);
            let block = Block::bordered().title(" Search GitHub · WoWInterface · CurseForge ");
            let inner = block.inner(area);
            f.render_widget(Clear, area);
            f.render_widget(block, area);
            let [input, body] = Layout::vertical([Constraint::Length(2), Constraint::Fill(1)]).areas(inner);
            let cursor = if *typing { "_" } else { "" };
            f.render_widget(Paragraph::new(format!("Search: {query}{cursor}")), input);
            if hits.is_empty() {
                f.render_widget(Paragraph::new("Type a name and press enter.").dim(), body);
            } else {
                let [results, preview] = Layout::horizontal([Constraint::Percentage(45), Constraint::Fill(1)]).areas(body);
                let items: Vec<Line> = hits.iter().map(|h| hit_line(h, &app.lock)).collect();
                let highlight = if *typing { Style::new() } else { Style::new().reversed() };
                let l = List::new(items).highlight_style(highlight).highlight_symbol("> ");
                f.render_stateful_widget(l, results, list);
                if let Some(h) = list.selected().and_then(|i| hits.get(i)) {
                    let key = hit_key(h);
                    let mut lines = vec![Line::from(h.name.clone().bold()), Line::default()];
                    lines.push(row("Source", &format!("{} {}", h.source.label(), h.id)));
                    lines.push(row("Author", &h.author));
                    lines.push(row(if h.source == Source::GitHub { "Updated" } else { "Version" }, shown(&h.version)));
                    if !h.desc.is_empty() {
                        lines.extend([Line::default(), Line::from(h.desc.clone()).italic()]);
                    }
                    if let Some(doc) = app.previews.get(&key) {
                        lines.push(Line::default());
                        lines.extend(doc_lines(doc));
                    }
                    let block = Block::new().borders(Borders::LEFT).padding(Padding::horizontal(1));
                    let inner = block.inner(preview);
                    f.render_widget(block, preview);
                    render_scrolled(f, lines, inner, &key, &mut app.scroll, &mut app.page);
                }
            }
            if *typing {
                "type a name · enter search · ↓ results · esc close".into()
            } else {
                "↑↓ pick · ctrl+d/u scroll · enter install · / new search · esc close".into()
            }
        }
    };
    let line = if app.status.is_empty() { help } else { format!("{} │ {help}", app.status) };
    let confirm = matches!(app.mode, Mode::ConfirmDelete | Mode::ConfirmSync(_));
    let style = if confirm { Style::new().yellow().bold() } else { Style::new() };
    f.render_widget(Paragraph::new(line).style(style), bottom);
}

fn home() -> PathBuf {
    env::var_os("HOME").expect("HOME not set").into()
}

fn subdirs(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !p.ends_with("__MACOSX"))
        .collect();
    v.sort();
    v
}

/// .toc file stems in a folder, shortest first.
fn toc_stems(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".toc").map(String::from))
        .collect();
    v.sort_by_key(|s| (s.len(), s.clone()));
    v
}

/// "QuestieDB_Cata" -> "QuestieDB", "Leatrix_Plus" -> "Leatrix_Plus".
fn toc_base(stem: &str) -> &str {
    match stem.rfind(['_', '-']) {
        Some(i) if FLAVORS.iter().any(|f| f.eq_ignore_ascii_case(&stem[i + 1..])) => &stem[..i],
        _ => stem,
    }
}

/// The toc the Forever client loads: Name_Forever.toc or Name-Forever.toc, else Name.toc.
fn client_toc<'a>(name: &str, stems: &'a [String]) -> Option<&'a String> {
    [format!("{name}_Forever"), format!("{name}-Forever"), name.to_string()]
        .into_iter()
        .find_map(|want| stems.iter().find(|s| s.eq_ignore_ascii_case(&want)))
}

/// WoW needs folder name == toc name. Zips from GitHub come as e.g. "Questie-master".
fn install_name(folder: &str, stems: &[String]) -> String {
    let bases: Vec<&str> = stems.iter().map(|s| toc_base(s)).collect();
    match bases.iter().min_by_key(|b| (b.len(), **b)) {
        Some(b) if !bases.contains(&folder) => b.to_string(),
        _ => folder.to_string(),
    }
}

/// First `## Key: value` line whose key matches.
fn field_where(toc: &str, key: impl Fn(&str) -> bool) -> Option<String> {
    toc.lines().find_map(|l| {
        let (k, v) = l.trim_start_matches('\u{feff}').strip_prefix("##")?.split_once(':')?;
        key(&k.trim().to_ascii_lowercase()).then(|| strip_codes(v))
    })
}

fn field(toc: &str, key: &str) -> String {
    field_where(toc, |k| k.eq_ignore_ascii_case(key)).unwrap_or_default()
}

/// WoW treats any key starting with "Dep" as RequiredDeps.
fn deps(toc: &str) -> Vec<String> {
    let v = field_where(toc, |k| k.starts_with("dep") || k == "requireddeps").unwrap_or_default();
    v.split([',', ' ']).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// Removes WoW escape codes: |cAARRGGBB colors, |r, |T...|t textures, || -> |.
fn strip_codes(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '|' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('c' | 'C') => _ = chars.nth(7),
            Some('r' | 'R') => {}
            Some('T') => {
                while let Some(c) = chars.next() {
                    if c == '|' && chars.next() == Some('t') {
                        break;
                    }
                }
            }
            Some('|') | None => out.push('|'),
            Some(other) => out.extend(['|', other]),
        }
    }
    out.trim().to_string()
}

/// The README in an addon folder. README.md is Markdown; others are shown as plain text.
fn read_readme(dir: &Path) -> Doc {
    let is_readme = |p: &PathBuf| p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().starts_with("readme"));
    let mut files: Vec<PathBuf> =
        fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| is_readme(p) && p.is_file()).collect();
    files.sort(); // README.md before README.txt
    let Some(path) = files.first() else { return Doc::None };
    let text = String::from_utf8_lossy(&fs::read(path).unwrap_or_default()).into_owned();
    let ext = path.extension().unwrap_or_default().to_ascii_lowercase();
    match () {
        _ if text.trim().is_empty() => Doc::None,
        _ if ext == "md" || ext == "markdown" => Doc::Markdown(text),
        _ => Doc::Plain(registry::plain(&text, false)),
    }
}

/// The text of the toc the client loads, else of any toc, else "".
fn read_toc(path: &Path) -> String {
    let stems = toc_stems(path);
    let dir = path.file_name().unwrap_or_default().to_string_lossy();
    client_toc(&dir, &stems)
        .or(stems.first())
        .and_then(|s| fs::read(path.join(format!("{s}.toc"))).ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

fn load(addons_dir: &Path) -> Vec<Addon> {
    let mut v: Vec<Addon> = subdirs(addons_dir)
        .into_iter()
        .filter_map(|path| {
            let dir = path.file_name()?.to_string_lossy().into_owned();
            if dir.starts_with('.') {
                return None;
            }
            let stems = toc_stems(&path);
            let loads = client_toc(&dir, &stems);
            let name = install_name(&dir, &stems);
            let problem = if loads.is_some() {
                None
            } else if stems.is_empty() {
                Some("No .toc file: this is not an addon folder.".into())
            } else if name != dir {
                Some(format!("Wrong folder name: WoW won't load it. Press f to rename it to {name}."))
            } else {
                Some("No .toc for this client: WoW won't load it.".into())
            };
            let toc = read_toc(&path);
            Some(Addon {
                title: field(&toc, "Title"),
                version: field(&toc, "Version"),
                interface: field(&toc, "Interface"),
                author: field(&toc, "Author"),
                deps: deps(&toc),
                notes: field(&toc, "Notes"),
                problem,
                rename_to: (loads.is_none() && name != dir).then_some(name),
                on_disk: true,
                readme: read_readme(&path),
                dir,
            })
        })
        .collect();
    v.sort_by_key(|a| a.dir.to_lowercase());
    v
}

fn download_zips() -> Vec<PathBuf> {
    let mut v: Vec<(SystemTime, PathBuf)> = fs::read_dir(home().join("Downloads"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("zip")))
        .map(|p| (fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH), p))
        .collect();
    v.sort_by_key(|a| std::cmp::Reverse(a.0));
    v.into_iter().map(|(_, p)| p).collect()
}

/// Moves to ~/.Trash with a timestamp suffix, so nothing is lost by mistake.
fn trash(p: &Path) -> io::Result<()> {
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    fs::rename(p, home().join(".Trash").join(format!("{name} {secs}")))
}

/// Runs a command; on failure the error carries its first stderr line.
fn sh(cmd: &mut Command) -> io::Result<Vec<u8>> {
    let out = cmd.stdin(Stdio::null()).output()?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let first = err.lines().next().unwrap_or("").trim();
    Err(io::Error::other(format!("{} failed: {first}", cmd.get_program().to_string_lossy())))
}

/// Same layout as the existing ~/wow-addons-backup-YYYY-MM-DD-HHMMSS/AddOns folders.
fn backup(addons_dir: &Path) -> io::Result<PathBuf> {
    let stamp = Command::new("date").arg("+%Y-%m-%d-%H%M%S").output()?.stdout;
    let dir = home().join(format!("wow-addons-backup-{}", String::from_utf8_lossy(&stamp).trim()));
    fs::create_dir_all(&dir)?;
    sh(Command::new("cp").arg("-R").arg(addons_dir).arg(dir.join("AddOns")))?;
    Ok(dir)
}

/// Topmost folders with a .toc, up to `depth` levels down.
fn find_addons(dir: &Path, depth: u8) -> Vec<PathBuf> {
    if !toc_stems(dir).is_empty() {
        return vec![dir.into()];
    }
    if depth == 0 {
        return vec![];
    }
    subdirs(dir).iter().flat_map(|d| find_addons(d, depth - 1)).collect()
}

/// Unzips into a temp folder inside AddOns (same volume, so rename works),
/// then moves every addon folder into place. Old versions go to Trash.
fn install(zip: &Path, addons_dir: &Path) -> io::Result<Vec<String>> {
    let tmp = addons_dir.join(".addon-manager-tmp");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir(&tmp)?;
    let res = (|| {
        // Unzip one level down, so a zip with its .toc at the root still gets a folder.
        let stem = zip.file_stem().unwrap_or_default();
        sh(Command::new("unzip").arg("-q").arg(zip).arg("-d").arg(tmp.join(stem)))?;
        let found = find_addons(&tmp, 3);
        if found.is_empty() {
            return Err(io::Error::other("no addon folder (.toc) in zip"));
        }
        let mut names = vec![];
        for d in found {
            let folder = d.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let name = install_name(&folder, &toc_stems(&d));
            let dest = addons_dir.join(&name);
            if dest.exists() {
                trash(&dest)?;
            }
            fs::rename(&d, &dest)?;
            names.push(name);
        }
        Ok(names)
    })();
    let _ = fs::remove_dir_all(&tmp);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn toc_parsing() {
        let toc = "\u{feff}## Interface: 16001\r\n## Title: Questie|cFF00FF00 v12.16.0|r\r\n## Notes: A helper\r\n## Dependencies: Ace3, LibStub\r\n";
        assert_eq!(field(toc, "Interface"), "16001");
        assert_eq!(field(toc, "title"), "Questie v12.16.0");
        assert_eq!(field(toc, "Notes"), "A helper");
        assert_eq!(field(toc, "Version"), "");
        assert_eq!(deps(toc), strs(&["Ace3", "LibStub"]));
        assert_eq!(deps("## RequiredDeps: Details\n## OptionalDeps: Ace3"), strs(&["Details"]));

        let atlas = r"|TInterface\AddOns\AtlasLootClassic\atlas_tga:16|t AtlasLoot Forever |cFF22B14C[Core]|r";
        assert_eq!(strip_codes(atlas), "AtlasLoot Forever [Core]");
        assert_eq!(strip_codes("a || b"), "a | b");
    }

    #[test]
    fn toc_names() {
        let questie = strs(&["Questie", "Questie_TBC", "Questie_Forever"]);
        assert_eq!(client_toc("Questie", &questie).unwrap(), "Questie_Forever");
        assert_eq!(install_name("Questie", &questie), "Questie");
        assert_eq!(install_name("Questie-master", &questie), "Questie");

        let db = strs(&["QuestieDB_TBC", "QuestieDB_Cata", "QuestieDB_Forever"]);
        assert_eq!(install_name("QuestieDB-master", &db), "QuestieDB");
        assert_eq!(client_toc("QuestieDB", &db).unwrap(), "QuestieDB_Forever");

        let trace = strs(&["QuestieTrace-Classic", "QuestieTrace-Forever"]);
        assert_eq!(client_toc("QuestieTrace", &trace).unwrap(), "QuestieTrace-Forever");
        assert_eq!(client_toc("QuestieTrace", &strs(&["QuestieTrace-Classic"])), None);

        assert_eq!(install_name("Leatrix_Plus", &strs(&["Leatrix_Plus"])), "Leatrix_Plus");
        assert_eq!(install_name("Details_Streamer", &strs(&["Details_Streamer-Wrath", "Details_Streamer"])), "Details_Streamer");
    }

    #[test]
    fn install_zips() {
        let root = env::temp_dir().join(format!("addon-manager-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (src, addons) = (root.join("src"), root.join("AddOns"));
        let mkzip = |name: &str, files: &[&str]| {
            let dir = src.join(name);
            for f in files {
                let p = dir.join(f);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, "## Title: x\n").unwrap();
            }
            let zip = root.join(format!("{name}.zip"));
            sh(Command::new("zip").arg("-qr").arg(&zip).arg(".").current_dir(&dir)).unwrap();
            zip
        };
        fs::create_dir_all(&addons).unwrap();

        // GitHub-style: repo-master/ wrapping two addon folders, one misnamed.
        let z = mkzip("repo", &["Repo-main/Foo/Foo.toc", "Repo-main/Foo/Libs/Lib/Lib.toc", "Repo-main/Bar-dev/Bar_Forever.toc"]);
        assert_eq!(install(&z, &addons).unwrap(), strs(&["Bar", "Foo"]));
        assert!(addons.join("Foo/Libs/Lib/Lib.toc").exists());
        assert!(addons.join("Bar/Bar_Forever.toc").exists());

        // .toc at the zip root, zip name doesn't match.
        let z = mkzip("Baz-1.2 (1)", &["Baz.toc", "core.lua"]);
        assert_eq!(install(&z, &addons).unwrap(), strs(&["Baz"]));
        assert!(addons.join("Baz/core.lua").exists());

        let z = mkzip("empty", &["readme.txt"]);
        assert!(install(&z, &addons).is_err());
        assert!(!addons.join(".addon-manager-tmp").exists());

        fs::create_dir(addons.join("Qux-main")).unwrap();
        fs::write(addons.join("Qux-main/Qux_Forever.toc"), "").unwrap();
        let loaded = load(&addons);
        let names: Vec<&str> = loaded.iter().map(|a| a.dir.as_str()).collect();
        assert_eq!(names, ["Bar", "Baz", "Foo", "Qux-main"]);
        assert_eq!(loaded[0].problem, None);
        assert_eq!(loaded[3].rename_to.as_deref(), Some("Qux"));
        fs::remove_dir_all(&root).unwrap();
    }
}

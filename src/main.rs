use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use ratatui::{
    crossterm::event::{self, Event, KeyCode, KeyEventKind},
    layout::{Constraint, Layout, Margin},
    style::{Style, Stylize},
    text::Line,
    widgets::{Block, Clear, List, ListState, Paragraph, Wrap},
    DefaultTerminal, Frame,
};

const DEFAULT_DIR: &str = "/Applications/World of Warcraft/_forever_";

struct Addon {
    dir: String,
    title: String,
    version: String,
    interface: String,
    author: String,
    deps: String,
    notes: String,
}

enum Mode {
    Browse,
    ConfirmDelete,
    PickZip(Vec<PathBuf>, ListState),
}

struct App {
    addons_dir: PathBuf,
    addons: Vec<Addon>,
    list: ListState,
    mode: Mode,
    status: String,
}

fn main() -> io::Result<()> {
    let root = env::args().nth(1).map(PathBuf::from).unwrap_or_else(|| DEFAULT_DIR.into());
    let addons_dir = root.join("Interface/AddOns");
    if !addons_dir.is_dir() {
        eprintln!("No AddOns folder at {}", addons_dir.display());
        std::process::exit(1);
    }
    let mut app = App {
        addons: load(&addons_dir),
        addons_dir,
        list: ListState::default().with_selected(Some(0)),
        mode: Mode::Browse,
        status: String::new(),
    };
    let mut terminal = ratatui::init();
    let res = run(&mut terminal, &mut app);
    ratatui::restore();
    res
}

fn run(terminal: &mut DefaultTerminal, app: &mut App) -> io::Result<()> {
    loop {
        terminal.draw(|f| draw(f, app))?;
        let Event::Key(k) = event::read()? else { continue };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        match &mut app.mode {
            Mode::Browse => match k.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Down | KeyCode::Char('j') => app.list.select_next(),
                KeyCode::Up | KeyCode::Char('k') => app.list.select_previous(),
                KeyCode::Char('d') if selected(app).is_some() => app.mode = Mode::ConfirmDelete,
                KeyCode::Char('r') => {
                    app.addons = load(&app.addons_dir);
                    app.status = "Reloaded".into();
                }
                KeyCode::Char('b') => {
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
                _ => {}
            },
            Mode::ConfirmDelete => {
                if k.code == KeyCode::Char('y') {
                    if let Some(dir) = selected(app).map(|a| a.dir.clone()) {
                        app.status = match trash(&app.addons_dir.join(&dir)) {
                            Ok(()) => format!("Moved {dir} to Trash"),
                            Err(e) => format!("Delete failed: {e}"),
                        };
                        app.addons = load(&app.addons_dir);
                    }
                }
                app.mode = Mode::Browse;
            }
            Mode::PickZip(zips, st) => match k.code {
                KeyCode::Down | KeyCode::Char('j') => st.select_next(),
                KeyCode::Up | KeyCode::Char('k') => st.select_previous(),
                KeyCode::Enter => {
                    if let Some(zip) = st.selected().and_then(|i| zips.get(i)).cloned() {
                        app.status = match install(&zip, &app.addons_dir) {
                            Ok(names) => format!("Installed {}", names.join(", ")),
                            Err(e) => format!("Install failed: {e}"),
                        };
                        app.addons = load(&app.addons_dir);
                    }
                    app.mode = Mode::Browse;
                }
                KeyCode::Esc | KeyCode::Char('q') => app.mode = Mode::Browse,
                _ => {}
            },
        }
    }
}

fn selected(app: &App) -> Option<&Addon> {
    app.list.selected().and_then(|i| app.addons.get(i))
}

fn draw(f: &mut Frame, app: &mut App) {
    let [main, bottom] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(f.area());
    let [left, right] = Layout::horizontal([Constraint::Percentage(40), Constraint::Fill(1)]).areas(main);

    let list = List::new(app.addons.iter().map(|a| a.dir.as_str()))
        .block(Block::bordered().title(format!(" AddOns ({}) ", app.addons.len())))
        .highlight_style(Style::new().reversed())
        .highlight_symbol("> ");
    f.render_stateful_widget(list, left, &mut app.list);

    let details: Vec<Line> = match selected(app) {
        Some(a) => {
            let row = |k: &str, v: &str| Line::from(format!("{k:<10} {}", if v.is_empty() { "-" } else { v }));
            vec![
                Line::from(a.title.clone().bold()),
                Line::default(),
                row("Folder", &a.dir),
                row("Version", &a.version),
                row("Interface", &a.interface),
                row("Author", &a.author),
                row("Requires", &a.deps),
                Line::default(),
                Line::from(a.notes.clone()),
            ]
        }
        None => vec![],
    };
    f.render_widget(
        Paragraph::new(details).wrap(Wrap { trim: false }).block(Block::bordered().title(" Details ")),
        right,
    );

    let help = match &mut app.mode {
        Mode::Browse => "↑↓/jk move · i install zip · d delete · b backup · r reload · q quit".to_string(),
        Mode::ConfirmDelete => format!("Move {} to Trash? y/n", selected(app).map_or("", |a| &a.dir)),
        Mode::PickZip(zips, st) => {
            let area = main.inner(Margin::new(main.width / 6, main.height / 6));
            let list = List::new(zips.iter().map(|p| p.file_name().unwrap_or_default().to_string_lossy()))
                .block(Block::bordered().title(" Install from ~/Downloads "))
                .highlight_style(Style::new().reversed())
                .highlight_symbol("> ");
            f.render_widget(Clear, area);
            f.render_stateful_widget(list, area, st);
            "↑↓ pick · enter install · esc cancel".to_string()
        }
    };
    let line = if app.status.is_empty() { help } else { format!("{} │ {help}", app.status) };
    f.render_widget(Paragraph::new(line), bottom);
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

/// The toc the Forever client reads: Name_Forever.toc, else Name.toc, else any.
fn pick_toc<'a>(name: &str, stems: &'a [String]) -> Option<&'a String> {
    let forever = format!("{name}_Forever");
    stems.iter().find(|s| **s == forever).or_else(|| stems.iter().find(|s| *s == name)).or(stems.first())
}

/// WoW needs folder name == toc name. Zips from GitHub come as e.g. "Questie-master".
fn install_name(folder: &str, stems: &[String]) -> String {
    let fits = stems.iter().any(|s| s == folder || s.starts_with(&format!("{folder}_")));
    if fits || stems.is_empty() { folder.to_string() } else { stems[0].clone() }
}

fn field(toc: &str, key: &str) -> String {
    toc.lines()
        .find_map(|l| {
            let (k, v) = l.trim_start_matches('\u{feff}').strip_prefix("##")?.split_once(':')?;
            k.trim().eq_ignore_ascii_case(key).then(|| strip_colors(v.trim()))
        })
        .unwrap_or_default()
}

/// Removes WoW color codes: |cAARRGGBB ... |r
fn strip_colors(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '|' {
            match chars.clone().next() {
                Some('c' | 'C') => {
                    chars.nth(8);
                    continue;
                }
                Some('r' | 'R') => {
                    chars.next();
                    continue;
                }
                _ => {}
            }
        }
        out.push(c);
    }
    out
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
            let toc = pick_toc(&dir, &stems)
                .and_then(|s| fs::read(path.join(format!("{s}.toc"))).ok())
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            let deps = [field(&toc, "Dependencies"), field(&toc, "RequiredDeps")].join(" ");
            Some(Addon {
                title: field(&toc, "Title"),
                version: field(&toc, "Version"),
                interface: field(&toc, "Interface"),
                author: field(&toc, "Author"),
                deps: deps.trim().to_string(),
                notes: field(&toc, "Notes"),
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

fn sh(cmd: &mut Command) -> io::Result<()> {
    let ok = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status()?.success();
    if ok { Ok(()) } else { Err(io::Error::other(format!("{:?} failed", cmd.get_program()))) }
}

/// Same layout as the existing ~/wow-addons-backup-YYYY-MM-DD-HHMMSS/AddOns folders.
fn backup(addons_dir: &Path) -> io::Result<PathBuf> {
    let stamp = Command::new("date").arg("+%Y-%m-%d-%H%M%S").output()?.stdout;
    let dir = home().join(format!("wow-addons-backup-{}", String::from_utf8_lossy(&stamp).trim()));
    fs::create_dir_all(&dir)?;
    sh(Command::new("cp").arg("-R").arg(addons_dir).arg(dir.join("AddOns")))?;
    Ok(dir)
}

/// Unzips into a temp folder inside AddOns (same volume, so rename works),
/// then moves every folder with a .toc into place. Old versions go to Trash.
fn install(zip: &Path, addons_dir: &Path) -> io::Result<Vec<String>> {
    let tmp = addons_dir.join(".addon-manager-tmp");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir(&tmp)?;
    let res = (|| {
        sh(Command::new("unzip").arg("-q").arg(zip).arg("-d").arg(&tmp))?;
        let mut found = vec![];
        for d in subdirs(&tmp) {
            if toc_stems(&d).is_empty() {
                found.extend(subdirs(&d).into_iter().filter(|s| !toc_stems(s).is_empty()));
            } else {
                found.push(d);
            }
        }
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

    #[test]
    fn toc_parsing() {
        let toc = "\u{feff}## Interface: 16001\n## Title: Questie|cFF00FF00 v12.16.0|r\n## Notes: A helper\n";
        assert_eq!(field(toc, "Interface"), "16001");
        assert_eq!(field(toc, "title"), "Questie v12.16.0");
        assert_eq!(field(toc, "Version"), "");

        let stems: Vec<String> = ["Questie", "Questie_TBC", "Questie_Forever"].map(String::from).into();
        assert_eq!(pick_toc("Questie", &stems).unwrap(), "Questie_Forever");
        assert_eq!(install_name("Questie", &stems), "Questie");
        assert_eq!(install_name("Questie-master", &stems), "Questie");
    }
}

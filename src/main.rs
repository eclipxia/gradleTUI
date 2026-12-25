use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListState, Paragraph};
use std::cmp::Reverse;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

struct Task {
    group: String,
    name: String,
    desc: String,
    hay: String,
}

const MARKERS: [&str; 5] = ["gradlew", "settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"];
const HELP: [(&str, &str); 15] = [
    ("Type", "fuzzy search tasks"),
    ("Enter", "run selected task"),
    ("Tab", "switch search / args field"),
    ("↑ ↓  ^n ^p", "move (also ^j ^k, PgUp/PgDn)"),
    ("^G", "cycle group filter"),
    ("^O", "cycle module filter"),
    ("^R", "reload task list"),
    ("?", "this help"),
    ("Esc  ^C", "quit (asks first)"),
    ("", ""),
    ("While a task runs", ""),
    ("↑ ↓  j k  PgUp PgDn", "scroll"),
    ("End", "follow output"),
    ("r", "re-run when finished"),
    ("Esc  q", "stop / go back"),
];
// Dracula, with the background pushed to pure black.
const BG: Color = Color::Rgb(0, 0, 0);
const FG: Color = Color::Rgb(0xf8, 0xf8, 0xf2);
const SELECTION: Color = Color::Rgb(0x44, 0x47, 0x5a);
const COMMENT: Color = Color::Rgb(0x62, 0x72, 0xa4);
const CYAN: Color = Color::Rgb(0x8b, 0xe9, 0xfd);
const GREEN: Color = Color::Rgb(0x50, 0xfa, 0x7b);
const ORANGE: Color = Color::Rgb(0xff, 0xb8, 0x6c);
const PINK: Color = Color::Rgb(0xff, 0x79, 0xc6);
const PURPLE: Color = Color::Rgb(0xbd, 0x93, 0xf9);
const RED: Color = Color::Rgb(0xff, 0x55, 0x55);
const YELLOW: Color = Color::Rgb(0xf1, 0xfa, 0x8c);

fn base() -> Style {
    Style::new().fg(FG).bg(BG)
}

/// Rounded box with a bold title.
fn panel(title: Line<'_>, border: Color) -> Block<'_> {
    Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(border)).style(base()).title(title)
}

/// Key pills (" Enter " in cyan) followed by what they do.
fn keys(items: &[(&str, &str)]) -> Line<'static> {
    let mut v = vec![];
    for (k, d) in items {
        v.push(Span::styled(format!(" {k} "), Style::new().fg(BG).bg(CYAN).add_modifier(Modifier::BOLD)));
        v.push(Span::styled(format!(" {d}  "), Style::new().fg(FG)));
    }
    Line::from(v)
}

fn help_lines() -> Vec<Line<'static>> {
    HELP.iter()
        .map(|(k, d)| {
            if d.is_empty() {
                Line::styled(format!(" {k}"), Style::new().fg(PINK).add_modifier(Modifier::BOLD))
            } else {
                Line::from(vec![Span::styled(format!(" {k:<21}"), Style::new().fg(CYAN).add_modifier(Modifier::BOLD)), Span::styled(*d, Style::new().fg(FG))])
            }
        })
        .collect()
}

/// Dim everything already drawn (a terminal can't blur), then draw a centered box on top.
fn popup(f: &mut ratatui::Frame, head: &str, text: Vec<Line<'static>>, hint: Line<'static>, c: Color) {
    let dim = |c: Color| match c {
        Color::Rgb(r, g, b) => Color::Rgb(r / 4, g / 4, b / 4),
        _ => Color::Rgb(0x20, 0x20, 0x20),
    };
    for cell in f.buffer_mut().content.iter_mut() {
        cell.set_fg(dim(cell.fg));
        if let Color::Rgb(..) = cell.bg {
            cell.set_bg(dim(cell.bg));
        }
    }
    let a = f.area();
    let w = (text.iter().map(Line::width).max().unwrap_or(0) as u16 + 4).max(hint.width() as u16 + 4).min(a.width);
    let h = (text.len() as u16 + 2).min(a.height);
    let r = Rect::new(a.x + (a.width - w) / 2, a.y + (a.height - h) / 2, w, h);
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(text).block(panel(title(head.into(), c), c).title_bottom(hint)), r);
}

fn title(s: String, c: Color) -> Line<'static> {
    Line::styled(format!(" {s} "), Style::new().fg(c).add_modifier(Modifier::BOLD))
}

const USAGE: &str = "gradleTui [--refresh] [--offline]\n  --refresh  ignore the cached task list\n  --offline  pass --offline to gradle";

fn find_root() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    cwd.ancestors().find(|d| MARKERS.iter().any(|m| d.join(m).exists())).map(Path::to_path_buf)
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | ':' | '-' | '.')
}

/// `tasks --all` output: "Group tasks" / "-----" header, then "name - description" lines.
fn parse(out: &str) -> Vec<Task> {
    let (mut tasks, mut group, mut prev) = (vec![], "Other".to_string(), "");
    for line in out.lines().filter(|l| !l.is_empty()) {
        if line.chars().all(|c| c == '-') && prev.ends_with(" tasks") {
            group = prev.trim_end_matches(" tasks").to_string();
        } else {
            let end = line.find(|c| !is_name_char(c)).unwrap_or(line.len());
            let (name, rest) = line.split_at(end);
            if !name.is_empty() && (rest.is_empty() || rest.starts_with(" - ")) {
                let desc = rest.trim_start_matches(" - ");
                tasks.push(Task { group: group.clone(), name: name.into(), desc: desc.into(), hay: format!("{name} {desc} {group}") });
            }
        }
        prev = line;
    }
    tasks
}

fn cache_path(root: &Path, ext: &str) -> PathBuf {
    let mut h = DefaultHasher::new();
    root.hash(&mut h);
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")).unwrap_or_else(std::env::temp_dir);
    base.join("gradletui").join(format!("{:x}.{ext}", h.finish()))
}

/// Newest mtime of any build script under `dir`; the cached task list is stale if older.
fn newest_build_mtime(dir: &Path, depth: u8) -> SystemTime {
    let mut newest = UNIX_EPOCH;
    let Ok(rd) = fs::read_dir(dir) else { return newest };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if depth > 0 && !name.starts_with('.') && name != "build" && name != "node_modules" {
                newest = newest.max(newest_build_mtime(&e.path(), depth - 1));
            }
        } else if name.ends_with(".gradle") || name.ends_with(".gradle.kts") || name == "gradle.properties" || name == "libs.versions.toml" {
            if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                newest = newest.max(m);
            }
        }
    }
    newest
}

fn load(root: &Path, gradle: &str, offline: bool, force: bool) -> Result<Vec<Task>, String> {
    let cache = cache_path(root, "tasks");
    let fresh = !force && fs::metadata(&cache).and_then(|m| m.modified()).is_ok_and(|c| c > newest_build_mtime(root, 4));
    if let Some(out) = fresh.then(|| fs::read_to_string(&cache).ok()).flatten() {
        return Ok(parse(&out));
    }
    let mut cmd = Command::new(gradle);
    cmd.args(["-q", "tasks", "--all"]).current_dir(root);
    if offline {
        cmd.arg("--offline");
    }
    let res = cmd.output().map_err(|e| e.to_string())?;
    if !res.status.success() {
        return Err(String::from_utf8_lossy(&res.stderr).into_owned());
    }
    let out = String::from_utf8_lossy(&res.stdout).into_owned();
    let _ = fs::create_dir_all(cache.parent().unwrap()).and_then(|_| fs::write(&cache, &out));
    Ok(parse(&out))
}

fn record(root: &Path, name: &str) {
    let p = cache_path(root, "history");
    let _ = fs::create_dir_all(p.parent().unwrap());
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{name}");
    }
}

/// A gradle run whose output streams into the TUI.
struct Run {
    name: String,
    child: Child,
    rx: Receiver<String>,
    lines: Vec<String>,
    status: Option<ExitStatus>,
    scroll: usize,
    follow: bool,
}

fn pipe(r: impl std::io::Read + Send + 'static, tx: mpsc::Sender<String>) {
    thread::spawn(move || {
        for l in BufReader::new(r).lines().map_while(Result::ok) {
            if tx.send(l.replace('\t', "    ")).is_err() {
                break;
            }
        }
    });
}

impl Run {
    fn spawn(gradle: &str, root: &Path, offline: bool, name: &str, args: &str) -> std::io::Result<Run> {
        let mut cmd = Command::new(gradle);
        cmd.arg(name).arg("--console=plain");
        if offline {
            cmd.arg("--offline");
        }
        // ponytail: stdin is null, so tasks that read input (e.g. run of a CLI app) won't work; add a raw-terminal mode if needed
        let mut child = cmd.args(args.split_whitespace()).current_dir(root).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let (tx, rx) = mpsc::channel();
        pipe(child.stdout.take().unwrap(), tx.clone());
        pipe(child.stderr.take().unwrap(), tx);
        let name = if args.is_empty() { name.into() } else { format!("{name} {args}") };
        Ok(Run { name, child, rx, lines: vec![], status: None, scroll: 0, follow: true })
    }

    fn pump(&mut self) {
        while let Ok(l) = self.rx.try_recv() {
            self.lines.push(l);
        }
        if self.status.is_none() {
            self.status = self.child.try_wait().ok().flatten();
        }
    }

    fn kill(&mut self) {
        if self.status.is_none() {
            let _ = self.child.kill();
        }
    }
}

fn module(name: &str) -> &str {
    name.rsplit_once(':').map_or("", |(m, _)| m.trim_start_matches(':'))
}

/// Step `cur` to the next of `opts` (sorted), wrapping back to no filter.
fn cycle(cur: &mut Option<String>, mut opts: Vec<String>) {
    opts.sort();
    opts.dedup();
    let next = match cur.as_ref() {
        None => opts.first(),
        Some(c) => opts.iter().skip_while(|o| *o != c).nth(1),
    };
    *cur = next.cloned();
}

fn style_line(l: &str) -> Line<'_> {
    let c = if l.starts_with("BUILD SUCCESSFUL") {
        GREEN
    } else if l.starts_with("BUILD FAILED") || l.starts_with("FAILURE") || l.contains("FAILED") || l.starts_with("e: ") {
        RED
    } else if l.starts_with("w: ") || l.contains("warning:") {
        ORANGE
    } else if l.starts_with("> Task ") {
        COMMENT
    } else {
        FG
    };
    Line::styled(l, Style::new().fg(c))
}

fn main() -> std::io::Result<()> {
    let flags: Vec<String> = std::env::args().skip(1).collect();
    if flags.iter().any(|f| f == "-h" || f == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let (refresh, offline) = (flags.iter().any(|f| f == "--refresh"), flags.iter().any(|f| f == "--offline"));
    let Some(root) = find_root() else {
        eprintln!("No Gradle project found");
        std::process::exit(1);
    };
    let gradle = if root.join("gradlew").exists() { "./gradlew" } else { "gradle" };
    eprintln!("Loading Gradle tasks...");
    let mut tasks = load(&root, gradle, offline, refresh).unwrap_or_else(|e| {
        eprint!("{e}");
        std::process::exit(1);
    });
    let mut history: Vec<String> = fs::read_to_string(cache_path(&root, "history")).unwrap_or_default().lines().map(String::from).collect();

    let (mut query, mut args, mut args_focus) = (String::new(), String::new(), false);
    let (mut confirm_quit, mut show_help, mut group_f, mut module_f) = (false, false, None::<String>, None::<String>);
    let (mut state, mut sel, mut run) = (ListState::default(), 0usize, None::<Run>);
    let mut matcher = Matcher::new(Config::DEFAULT);
    let mut term = ratatui::init();
    loop {
        if let Some(r) = run.as_mut() {
            r.pump();
            term.draw(|f| {
                let [area, foot] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(f.area());
                let height = area.height.saturating_sub(2) as usize;
                let max = r.lines.len().saturating_sub(height);
                r.scroll = if r.follow { max } else { r.scroll.min(max) };
                r.follow = r.scroll >= max;
                let (head, border) = match r.status {
                    None => (title(format!("⏵ Running: {}", r.name), YELLOW), YELLOW),
                    Some(s) if s.success() => (title(format!("✔ Done: {}", r.name), GREEN), GREEN),
                    Some(s) => (title(format!("✘ Failed ({s}): {}", r.name), RED), RED),
                };
                // Only the visible slice: cost stays flat as output grows, and no u16 scroll limit.
                let body: Vec<Line> = r.lines.iter().skip(r.scroll).take(height).map(|l| style_line(l)).collect();
                f.render_widget(Paragraph::new(body).style(base()).block(panel(head, border)), area);
                let hint = match r.status {
                    None => keys(&[("↑↓", "scroll"), ("PgUp/PgDn", "page"), ("End", "follow"), ("Esc", "stop")]),
                    Some(_) => keys(&[("r", "re-run"), ("↑↓", "scroll"), ("PgUp/PgDn", "page"), ("Esc", "back")]),
                };
                f.render_widget(Paragraph::new(hint).style(base()), foot);
            })?;
            if !event::poll(Duration::from_millis(100))? {
                continue;
            }
            let Event::Key(k) = event::read()? else { continue };
            let page = term.size()?.height as usize;
            match k.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    r.kill();
                    run = None;
                }
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => r.kill(),
                KeyCode::Char('r') if r.status.is_some() => {
                    let (name, a) = (r.name.split_whitespace().next().unwrap_or("").to_string(), args.clone());
                    run = Some(Run::spawn(gradle, &root, offline, &name, &a)?);
                }
                KeyCode::Up | KeyCode::Char('k') => (r.follow, r.scroll) = (false, r.scroll.saturating_sub(1)),
                KeyCode::Down | KeyCode::Char('j') => r.scroll += 1,
                KeyCode::PageUp => (r.follow, r.scroll) = (false, r.scroll.saturating_sub(page)),
                KeyCode::PageDown => r.scroll += page,
                KeyCode::End | KeyCode::Char('G') => r.follow = true,
                _ => {}
            }
            continue;
        }

        let mut hits: Vec<(&str, &Task)> = if query.is_empty() {
            let mut seen = vec![];
            let recent = history.iter().rev().filter(|n| !seen.contains(n) && { seen.push(n); true }).take(5);
            let recent = recent.filter_map(|n| tasks.iter().find(|t| &t.name == n)).map(|t| ("Recent", t));
            recent.chain(tasks.iter().map(|t| (t.group.as_str(), t))).collect()
        } else {
            let pat = Pattern::parse(&query, CaseMatching::Ignore, Normalization::Smart);
            let mut buf = vec![];
            let mut scored: Vec<_> = tasks
                .iter()
                .filter_map(|t| {
                    pat.score(Utf32Str::new(&t.hay, &mut buf), &mut matcher).map(|s| (s, t))
                })
                .collect();
            scored.sort_by_key(|&(s, _)| Reverse(s));
            scored.into_iter().map(|(_, t)| (t.group.as_str(), t)).collect()
        };
        hits.retain(|(_, t)| group_f.as_ref().is_none_or(|g| *g == t.group) && module_f.as_ref().is_none_or(|m| m == module(&t.name)));
        sel = sel.min(hits.len().saturating_sub(1));
        let flat = !query.is_empty();
        let (mut rows, mut sel_row) = (vec![], None);
        for (i, (group, t)) in hits.iter().enumerate() {
            if !flat && (i == 0 || hits[i - 1].0 != *group) {
                rows.push(Line::from(Span::styled(format!("▾ {group}"), Style::new().fg(PINK).add_modifier(Modifier::BOLD))));
            }
            if i == sel {
                sel_row = Some(rows.len());
            }
            let name = Span::styled(format!("{:<36} ", t.name), Style::new().fg(GREEN));
            rows.push(if flat {
                Line::from(vec![name, Span::styled(t.desc.as_str(), Style::new().fg(FG)), Span::styled(format!("  [{group}]"), Style::new().fg(COMMENT))])
            } else {
                let last = hits.get(i + 1).is_none_or(|n| n.0 != *group);
                Line::from(vec![Span::styled(if last { " └─ " } else { " ├─ " }, Style::new().fg(COMMENT)), name, Span::styled(t.desc.as_str(), Style::new().fg(FG))])
            });
        }
        state.select(sel_row);
        let cur = |on: bool| if on { "▏" } else { "" };
        term.draw(|f| {
            let [list_area, input, foot] = Layout::vertical([Constraint::Min(1), Constraint::Length(4), Constraint::Length(1)]).areas(f.area());
            let list = List::new(rows)
                .block(panel(
                    title(
                        format!(
                            "Gradle tasks ({}/{}){}{}",
                            hits.len(),
                            tasks.len(),
                            group_f.as_ref().map_or(String::new(), |g| format!(" · group: {g}")),
                            module_f.as_ref().map_or(String::new(), |m| format!(" · module: {}", if m.is_empty() { "(root)" } else { m })),
                        ),
                        PURPLE,
                    ),
                    PURPLE,
                ))
                .highlight_symbol("▸ ")
                .highlight_style(Style::new().bg(SELECTION).add_modifier(Modifier::BOLD));
            f.render_stateful_widget(list, list_area, &mut state);
            let field = |label: &'static str, val: &str, on: bool| {
                let lc = if on { PINK } else { COMMENT };
                Line::from(vec![
                    Span::styled(label, Style::new().fg(lc).add_modifier(Modifier::BOLD)),
                    Span::styled(format!("{val}{}", cur(on)), Style::new().fg(FG)),
                ])
            };
            let text = vec![field("  search ❯ ", &query, !args_focus), field("  args   ❯ ", &args, args_focus)];
            f.render_widget(Paragraph::new(text).block(panel(title("Filter".into(), CYAN), CYAN)), input);
            let hint = keys(&[("Enter", "run"), ("Tab", "search/args"), ("^G", "group"), ("^O", "module"), ("^R", "reload"), ("?", "help"), ("Esc", "quit")]);
            f.render_widget(Paragraph::new(hint).style(base()), foot);
            if show_help {
                popup(f, "Help", help_lines(), keys(&[("any key", "close")]), PINK);
            }
            if confirm_quit {
                popup(f, "Quit?", vec![Line::raw(""), Line::raw("  Quit gradleTui?"), Line::raw("")], keys(&[("y", "quit"), ("any other key", "stay")]), ORANGE);
            }
        })?;
        let Event::Key(k) = event::read()? else { continue };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if confirm_quit {
            match k.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => break,
                KeyCode::Char('c') if ctrl => break,
                _ => confirm_quit = false,
            }
            continue;
        }
        if std::mem::take(&mut show_help) {
            continue;
        }
        match k.code {
            KeyCode::Char('?') => show_help = true,
            KeyCode::Esc => confirm_quit = true,
            KeyCode::Char('c') if ctrl => confirm_quit = true,
            KeyCode::Char('r') if ctrl => {
                ratatui::restore();
                eprintln!("Reloading Gradle tasks...");
                if let Ok(t) = load(&root, gradle, offline, true) {
                    tasks = t;
                }
                term = ratatui::init();
            }
            KeyCode::Char('g') if ctrl => cycle(&mut group_f, tasks.iter().map(|t| t.group.clone()).collect()),
            KeyCode::Char('o') if ctrl => cycle(&mut module_f, tasks.iter().map(|t| module(&t.name).to_string()).collect()),
            KeyCode::Enter => {
                if let Some((_, t)) = hits.get(sel) {
                    let name = t.name.clone();
                    record(&root, &name);
                    history.push(name.clone());
                    run = Some(Run::spawn(gradle, &root, offline, &name, &args)?);
                }
            }
            KeyCode::Tab | KeyCode::BackTab => args_focus = !args_focus,
            KeyCode::Down => sel += 1,
            KeyCode::Up => sel = sel.saturating_sub(1),
            KeyCode::PageDown => sel += 10,
            KeyCode::PageUp => sel = sel.saturating_sub(10),
            KeyCode::Char('n' | 'j') if ctrl => sel += 1,
            KeyCode::Char('p' | 'k') if ctrl => sel = sel.saturating_sub(1),
            KeyCode::Backspace => drop(if args_focus { args.pop() } else { query.pop() }),
            KeyCode::Char(c) if !ctrl => {
                if args_focus {
                    args.push(c);
                } else {
                    query.push(c);
                    sel = 0;
                }
            }
            _ => {}
        }
    }
    ratatui::restore();
    Ok(())
}

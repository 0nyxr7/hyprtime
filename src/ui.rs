//! The dashboard: five views over the same log, with period / text / app filters.

use std::io;
use std::time::Duration;

use chrono::{Local, TimeZone};
use ratatui::{
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Bar, BarChart, BarGroup, Block, BorderType, Cell, Paragraph, Row, Table, TableState, Tabs},
    DefaultTerminal, Frame,
};

use crate::store::{now_secs, AppRow, Days, Filter, Store, WinRow};

const PERIODS: [&str; 5] = ["Today", "Yesterday", "7 days", "30 days", "90 days"];
const TABS: [&str; 5] = ["Overview", "Apps", "Windows", "Timeline", "Trends"];
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

const DIM: Color = Color::Rgb(88, 96, 128);
const TXT: Color = Color::Rgb(220, 225, 240);
const ACCENT: Color = Color::Rgb(0, 230, 200);
const VIOLET: Color = Color::Rgb(190, 110, 255);
const AMBER: Color = Color::Rgb(255, 176, 64);
const SEL_BG: Color = Color::Rgb(34, 42, 74);
const EMPTY: Color = Color::Rgb(40, 46, 70);

const PALETTE: [Color; 12] = [
    Color::Rgb(0, 230, 200),
    Color::Rgb(190, 110, 255),
    Color::Rgb(255, 176, 64),
    Color::Rgb(90, 160, 255),
    Color::Rgb(255, 90, 130),
    Color::Rgb(130, 230, 90),
    Color::Rgb(255, 220, 80),
    Color::Rgb(80, 220, 255),
    Color::Rgb(255, 120, 220),
    Color::Rgb(160, 140, 255),
    Color::Rgb(120, 255, 170),
    Color::Rgb(255, 140, 100),
];

// -------------------------------------------------------------- helpers ---

fn app_color(name: &str) -> Color {
    let mut h: u32 = 2166136261;
    for b in name.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    PALETTE[h as usize % PALETTE.len()]
}

fn st(c: Color) -> Style {
    Style::new().fg(c)
}

fn bold(c: Color) -> Style {
    Style::new().fg(c).add_modifier(Modifier::BOLD)
}

fn fmt_dur(s: i64) -> String {
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}s", s.max(0))
    }
}

const PART: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];

fn bar(ratio: f64, width: usize) -> String {
    let eighths = (ratio.clamp(0.0, 1.0) * width as f64 * 8.0).round() as usize;
    let (full, rem) = (eighths / 8, eighths % 8);
    let mut s = "█".repeat(full.min(width));
    if rem > 0 && full < width {
        s.push_str(PART[rem]);
    }
    s
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

fn local_fmt(ts: i64, fmt: &str) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|d| d.format(fmt).to_string())
        .unwrap_or_default()
}

fn ago(ts: i64) -> String {
    let d = now_secs() - ts;
    if d < 5 {
        "● now".into()
    } else if d < 60 {
        format!("{d}s ago")
    } else if d < 3600 {
        format!("{}m ago", d / 60)
    } else if d < 6 * 3600 {
        format!("{}h ago", d / 3600)
    } else {
        local_fmt(ts, "%a %H:%M")
    }
}

fn heat_color(t: f64) -> Color {
    let t = t.clamp(0.0, 1.0);
    let lerp = |a: u8, b: u8, x: f64| (a as f64 + (b as f64 - a as f64) * x) as u8;
    let (c0, c1, c2) = ((26u8, 30u8, 52u8), (0u8, 200u8, 190u8), (255u8, 60u8, 200u8));
    let (a, b, x) = if t < 0.5 { (c0, c1, t * 2.0) } else { (c1, c2, (t - 0.5) * 2.0) };
    Color::Rgb(lerp(a.0, b.0, x), lerp(a.1, b.1, x), lerp(a.2, b.2, x))
}

fn panel(title: &str) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(st(DIM))
        .title(Line::from(Span::styled(format!(" {title} "), bold(ACCENT))))
}

fn card(f: &mut Frame, a: Rect, title: &str, big: String, small: String, c: Color) {
    let blk = panel(title);
    let inner = blk.inner(a);
    f.render_widget(blk, a);
    let p = Paragraph::new(vec![
        Line::raw(""),
        Line::from(Span::styled(big, bold(c))),
        Line::from(Span::styled(small, st(DIM))),
    ])
    .alignment(Alignment::Center);
    f.render_widget(p, inner);
}

fn empty_note(f: &mut Frame, a: Rect, title: &str) {
    let p = Paragraph::new(vec![
        Line::raw(""),
        Line::from(Span::styled("  nothing recorded for this selection", st(DIM))),
        Line::from(Span::styled(
            "  (is `hyprtime daemon` running? try another period with p, or Esc to clear filters)",
            st(DIM),
        )),
    ])
    .block(panel(title));
    f.render_widget(p, a);
}

// ------------------------------------------------------------------ app ---

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Time,
    Name,
    Recent,
}

impl Sort {
    fn label(self) -> &'static str {
        match self {
            Sort::Time => "time",
            Sort::Name => "name",
            Sort::Recent => "recent",
        }
    }
    fn next(self) -> Sort {
        match self {
            Sort::Time => Sort::Name,
            Sort::Name => Sort::Recent,
            Sort::Recent => Sort::Time,
        }
    }
}

pub struct App {
    store: Store,
    tab: usize,
    period: usize,
    text: String,
    editing: bool,
    class: Option<String>,
    sort: Sort,
    table: TableState,
    day_off: i64,
    nrows: usize,
    quit: bool,
}

pub fn run() -> io::Result<()> {
    let mut term = ratatui::init();
    let res = App::new().run(&mut term);
    ratatui::restore();
    res
}

impl App {
    fn new() -> App {
        let mut table = TableState::default();
        table.select(Some(0));
        App {
            store: Store::new(),
            tab: 0,
            period: 0,
            text: String::new(),
            editing: false,
            class: None,
            sort: Sort::Time,
            table,
            day_off: 0,
            nrows: 0,
            quit: false,
        }
    }

    fn run(&mut self, term: &mut DefaultTerminal) -> io::Result<()> {
        while !self.quit {
            self.store.refresh();
            term.draw(|f| self.draw(f))?;
            if event::poll(Duration::from_millis(1000))? {
                if let Event::Key(k) = event::read()? {
                    if k.kind == KeyEventKind::Press {
                        self.on_key(k);
                    }
                }
            }
        }
        Ok(())
    }

    // ----------------------------------------------------------- state ---

    fn filter(&self) -> Filter {
        Filter { text: self.text.to_lowercase(), class: self.class.clone() }
    }

    fn period_days(&self) -> Days {
        let today = Local::now().date_naive();
        let back = |n: i64| today - chrono::Duration::days(n);
        match self.period {
            0 => Days::new(today, 1),
            1 => Days::new(back(1), 1),
            2 => Days::new(back(6), 7),
            3 => Days::new(back(29), 30),
            _ => Days::new(back(89), 90),
        }
    }

    fn apps_sorted(&self) -> Vec<AppRow> {
        let days = self.period_days();
        let mask = self.store.mask(&self.filter());
        let mut v = self.store.apps(&mask, days.lo(), days.hi());
        match self.sort {
            Sort::Time => v.sort_by(|a, b| b.secs.cmp(&a.secs)),
            Sort::Recent => v.sort_by(|a, b| b.last.cmp(&a.last)),
            Sort::Name => v.sort_by(|a, b| {
                self.store
                    .class_name(a.class)
                    .to_lowercase()
                    .cmp(&self.store.class_name(b.class).to_lowercase())
            }),
        }
        v
    }

    fn windows_sorted(&self) -> Vec<WinRow> {
        let days = self.period_days();
        let mask = self.store.mask(&self.filter());
        let mut v = self.store.windows(&mask, days.lo(), days.hi());
        match self.sort {
            Sort::Time => v.sort_by(|a, b| b.secs.cmp(&a.secs)),
            Sort::Recent => v.sort_by(|a, b| b.last.cmp(&a.last)),
            Sort::Name => v.sort_by(|a, b| {
                self.store
                    .class_name(a.class)
                    .to_lowercase()
                    .cmp(&self.store.class_name(b.class).to_lowercase())
                    .then(b.secs.cmp(&a.secs))
            }),
        }
        v
    }

    fn reset_sel(&mut self) {
        self.table.select(Some(0));
    }

    fn move_sel(&mut self, d: i32) {
        if self.nrows == 0 {
            return;
        }
        let cur = self.table.selected().unwrap_or(0) as i32;
        let n = (cur + d).clamp(0, self.nrows as i32 - 1);
        self.table.select(Some(n as usize));
    }

    // ------------------------------------------------------------ input ---

    fn on_key(&mut self, k: KeyEvent) {
        if self.editing {
            match k.code {
                KeyCode::Enter => self.editing = false,
                KeyCode::Esc => {
                    self.editing = false;
                    self.text.clear();
                }
                KeyCode::Backspace => {
                    self.text.pop();
                }
                KeyCode::Char(c) => self.text.push(c),
                _ => {}
            }
            self.reset_sel();
            return;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('/') => self.editing = true,
            KeyCode::Esc => {
                self.text.clear();
                self.class = None;
                self.reset_sel();
            }
            KeyCode::Tab => {
                self.tab = (self.tab + 1) % TABS.len();
                self.reset_sel();
            }
            KeyCode::BackTab => {
                self.tab = (self.tab + TABS.len() - 1) % TABS.len();
                self.reset_sel();
            }
            KeyCode::Char(c @ '1'..='5') => {
                self.tab = c as usize - '1' as usize;
                self.reset_sel();
            }
            KeyCode::Char('p') => {
                self.period = (self.period + 1) % PERIODS.len();
                self.reset_sel();
            }
            KeyCode::Char('P') => {
                self.period = (self.period + PERIODS.len() - 1) % PERIODS.len();
                self.reset_sel();
            }
            KeyCode::Char('s') => self.sort = self.sort.next(),
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::PageDown => self.move_sel(10),
            KeyCode::PageUp => self.move_sel(-10),
            KeyCode::Home | KeyCode::Char('g') => self.reset_sel(),
            KeyCode::Left | KeyCode::Char('h') => {
                if self.tab == 3 {
                    self.day_off -= 1;
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if self.tab == 3 {
                    self.day_off = (self.day_off + 1).min(0);
                }
            }
            KeyCode::Enter => {
                if self.tab == 1 {
                    let sel = self.table.selected().unwrap_or(0);
                    if let Some(a) = self.apps_sorted().get(sel) {
                        self.class = Some(self.store.class_name(a.class).to_string());
                        self.tab = 2;
                        self.reset_sel();
                    }
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------- draw ---

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        let [head, body, foot] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(4),
            Constraint::Length(2),
        ])
        .areas(area);
        self.draw_head(f, head);
        match self.tab {
            0 => self.overview(f, body),
            1 => self.apps_tab(f, body),
            2 => self.windows_tab(f, body),
            3 => self.timeline_tab(f, body),
            _ => self.trends_tab(f, body),
        }
        self.draw_foot(f, foot);
    }

    fn draw_head(&self, f: &mut Frame, a: Rect) {
        let blk = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(st(DIM))
            .title(Line::from(vec![
                Span::styled(" ◈ ", st(ACCENT)),
                Span::styled("hyprtime ", bold(TXT)),
            ]));
        let inner = blk.inner(a);
        f.render_widget(blk, a);

        let mut right = vec![Span::styled(PERIODS[self.period].to_string(), bold(AMBER))];
        right.push(Span::styled(format!("  sort:{}", self.sort.label()), st(DIM)));
        if let Some(c) = &self.class {
            right.push(Span::styled(format!("  [{c}]"), st(VIOLET)));
        }
        if self.editing || !self.text.is_empty() {
            let cursor = if self.editing { "▌" } else { "" };
            right.push(Span::styled(format!("  /{}{}", self.text, cursor), st(ACCENT)));
        }
        right.push(Span::raw(" "));
        let right = Line::from(right);
        let rw = (right.width() as u16).min(inner.width / 2);
        let [ta, ra] =
            Layout::horizontal([Constraint::Min(10), Constraint::Length(rw)]).areas(inner);

        let titles: Vec<Line> = TABS
            .iter()
            .enumerate()
            .map(|(i, t)| Line::from(format!(" {} {} ", i + 1, t)))
            .collect();
        f.render_widget(
            Tabs::new(titles)
                .select(self.tab)
                .style(st(DIM))
                .highlight_style(bold(ACCENT).add_modifier(Modifier::UNDERLINED))
                .divider(Span::styled("│", st(DIM))),
            ta,
        );
        f.render_widget(Paragraph::new(right).alignment(Alignment::Right), ra);
    }

    fn draw_foot(&self, f: &mut Frame, a: Rect) {
        let live = match self.store.live_info() {
            Some((c, t, d)) => Line::from(vec![
                Span::styled(
                    " ● LIVE ",
                    Style::new().fg(Color::Black).bg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {c}"), bold(app_color(c))),
                Span::styled(format!("  {}  ", trunc(t, 60)), st(DIM)),
                Span::styled(fmt_dur(d), st(TXT)),
            ]),
            None => Line::from(Span::styled(
                " ○ no live window — daemon stopped or desktop idle (hyprtime daemon)",
                st(DIM),
            )),
        };
        let hints = Line::from(Span::styled(
            " Tab/1-5 view · ↑↓ select · ↵ open app · p/P period · s sort · / filter · Esc clear · ←→ day · q quit",
            st(DIM),
        ));
        f.render_widget(Paragraph::new(vec![live, hints]), a);
    }

    // --------------------------------------------------------- overview ---

    fn overview(&mut self, f: &mut Frame, area: Rect) {
        let days = self.period_days();
        let (lo, hi) = (days.lo(), days.hi());
        let mask = self.store.mask(&self.filter());
        let mut apps = self.store.apps(&mask, lo, hi);
        apps.sort_by(|a, b| b.secs.cmp(&a.secs));
        let total: i64 = apps.iter().map(|a| a.secs).sum();
        let nwin: usize = apps.iter().map(|a| a.windows).sum();
        let (lg, lg_class) = self.store.longest(&mask, lo, hi);
        let hourly = self.store.hourly(&mask, &days);

        let [cards, rest] =
            Layout::vertical([Constraint::Length(5), Constraint::Min(5)]).areas(area);
        let c: [Rect; 4] = Layout::horizontal([Constraint::Percentage(25); 4]).areas(cards);

        card(f, c[0], "Screen time", fmt_dur(total), PERIODS[self.period].to_string(), ACCENT);
        match apps.first() {
            Some(t) => {
                let name = self.store.class_name(t.class);
                card(
                    f,
                    c[1],
                    "Top app",
                    trunc(name, (c[1].width as usize).saturating_sub(4)),
                    format!("{} · {}%", fmt_dur(t.secs), t.secs * 100 / total.max(1)),
                    app_color(name),
                );
            }
            None => card(f, c[1], "Top app", "—".into(), String::new(), DIM),
        }
        card(f, c[2], "Windows", nwin.to_string(), format!("{} apps", apps.len()), VIOLET);
        card(
            f,
            c[3],
            "Longest focus",
            fmt_dur(lg),
            trunc(self.store.class_name(lg_class), (c[3].width as usize).saturating_sub(4)),
            AMBER,
        );

        if total == 0 {
            empty_note(f, rest, "Activity");
            return;
        }

        let [left, right] =
            Layout::horizontal([Constraint::Percentage(58), Constraint::Percentage(42)])
                .areas(rest);

        // hourly activity
        let inner_w = left.width.saturating_sub(2) as usize;
        let bw = (inner_w / 24).saturating_sub(1).clamp(1, 5) as u16;
        let peak = hourly.iter().copied().max().unwrap_or(1).max(1);
        let bars: Vec<Bar> = hourly
            .iter()
            .enumerate()
            .map(|(h, s)| {
                let label = if bw >= 2 { format!("{h:02}") } else { String::new() };
                Bar::default()
                    .value((*s / 60) as u64)
                    .label(Line::from(label))
                    .style(st(heat_color(*s as f64 / peak as f64 * 0.8 + 0.1)))
                    .value_style(Style::new().fg(Color::Black).bg(ACCENT))
            })
            .collect();
        f.render_widget(
            BarChart::default()
                .block(panel("Activity by hour · minutes"))
                .data(BarGroup::default().bars(&bars))
                .bar_width(bw)
                .bar_gap(1)
                .label_style(st(DIM)),
            left,
        );

        // top apps
        let inner_w = right.width.saturating_sub(2) as usize;
        let name_w = 14usize.min(inner_w / 3).max(6);
        let bar_w = inner_w.saturating_sub(name_w + 1 + 1 + 8 + 1 + 4).min(30);
        let maxs = apps.first().map(|a| a.secs).unwrap_or(1).max(1);
        let mut lines = Vec::new();
        for a in apps.iter().take(right.height.saturating_sub(2) as usize) {
            let name = self.store.class_name(a.class);
            let col = app_color(name);
            lines.push(Line::from(vec![
                Span::styled(format!("{:<name_w$} ", trunc(name, name_w)), st(TXT)),
                Span::styled(
                    format!("{:<bar_w$} ", bar(a.secs as f64 / maxs as f64, bar_w)),
                    st(col),
                ),
                Span::styled(format!("{:>8} ", fmt_dur(a.secs)), st(TXT)),
                Span::styled(format!("{:>3}%", a.secs * 100 / total.max(1)), st(DIM)),
            ]));
        }
        f.render_widget(Paragraph::new(lines).block(panel("Top apps")), right);
    }

    // ------------------------------------------------------------- apps ---

    fn apps_tab(&mut self, f: &mut Frame, area: Rect) {
        let apps = self.apps_sorted();
        self.nrows = apps.len();
        if apps.is_empty() {
            empty_note(f, area, "Apps");
            return;
        }
        let total: i64 = apps.iter().map(|a| a.secs).sum();
        let maxs = apps.iter().map(|a| a.secs).max().unwrap_or(1).max(1);
        let rows: Vec<Row> = apps
            .iter()
            .map(|a| {
                let name = self.store.class_name(a.class);
                let col = app_color(name);
                Row::new(vec![
                    Cell::from(Span::styled("●", st(col))),
                    Cell::from(Span::styled(name.to_string(), st(TXT))),
                    Cell::from(fmt_dur(a.secs)),
                    Cell::from(Span::styled(bar(a.secs as f64 / maxs as f64, 24), st(col))),
                    Cell::from(format!("{:>3}%", a.secs * 100 / total.max(1))),
                    Cell::from(a.windows.to_string()),
                    Cell::from(ago(a.last)),
                ])
            })
            .collect();
        let header = Row::new(["", "App", "Time", "", "Share", "Wins", "Last active"])
            .style(bold(DIM));
        let table = Table::new(
            rows,
            [
                Constraint::Length(2),
                Constraint::Min(14),
                Constraint::Length(9),
                Constraint::Length(26),
                Constraint::Length(6),
                Constraint::Length(5),
                Constraint::Length(13),
            ],
        )
        .header(header)
        .block(panel(&format!("Apps · {} · ↵ to inspect windows", fmt_dur(total))))
        .row_highlight_style(Style::new().bg(SEL_BG).add_modifier(Modifier::BOLD))
        .highlight_symbol("▶ ");
        self.clamp_sel();
        f.render_stateful_widget(table, area, &mut self.table);
    }

    // ---------------------------------------------------------- windows ---

    fn windows_tab(&mut self, f: &mut Frame, area: Rect) {
        let wins = self.windows_sorted();
        self.nrows = wins.len();
        if wins.is_empty() {
            empty_note(f, area, "Windows");
            return;
        }
        let total: i64 = wins.iter().map(|w| w.secs).sum();
        let maxs = wins.iter().map(|w| w.secs).max().unwrap_or(1).max(1);
        let rows: Vec<Row> = wins
            .iter()
            .map(|w| {
                let name = self.store.class_name(w.class);
                let col = app_color(name);
                Row::new(vec![
                    Cell::from(Span::styled("●", st(col))),
                    Cell::from(Span::styled(name.to_string(), st(col))),
                    Cell::from(Span::styled(self.store.title_name(w.title).to_string(), st(TXT))),
                    Cell::from(fmt_dur(w.secs)),
                    Cell::from(Span::styled(bar(w.secs as f64 / maxs as f64, 14), st(col))),
                    Cell::from(ago(w.last)),
                ])
            })
            .collect();
        let header =
            Row::new(["", "App", "Window title", "Time", "", "Last active"]).style(bold(DIM));
        let table = Table::new(
            rows,
            [
                Constraint::Length(2),
                Constraint::Length(16),
                Constraint::Min(20),
                Constraint::Length(9),
                Constraint::Length(15),
                Constraint::Length(13),
            ],
        )
        .header(header)
        .block(panel(&format!("Windows · {} windows · {}", wins.len(), fmt_dur(total))))
        .row_highlight_style(Style::new().bg(SEL_BG).add_modifier(Modifier::BOLD))
        .highlight_symbol("▶ ");
        self.clamp_sel();
        f.render_stateful_widget(table, area, &mut self.table);
    }

    fn clamp_sel(&mut self) {
        if self.nrows == 0 {
            self.table.select(None);
        } else {
            let s = self.table.selected().unwrap_or(0).min(self.nrows - 1);
            self.table.select(Some(s));
        }
    }

    // --------------------------------------------------------- timeline ---

    fn timeline_tab(&mut self, f: &mut Frame, area: Rect) {
        let mask = self.store.mask(&self.filter());
        let today = Local::now().date_naive();
        let date = today + chrono::Duration::days(self.day_off);
        let days = Days::new(date, 1);
        let (lo, hi) = (days.lo(), days.hi());
        let mut apps = self.store.apps(&mask, lo, hi);
        apps.sort_by(|a, b| b.secs.cmp(&a.secs));
        let total: i64 = apps.iter().map(|a| a.secs).sum();

        let [strip, lower] =
            Layout::vertical([Constraint::Length(7), Constraint::Min(3)]).areas(area);
        let tag = if self.day_off == 0 { " · today".to_string() } else { String::new() };
        let blk = panel(&format!("{}{} · {}", date.format("%A %d %b %Y"), tag, fmt_dur(total)));
        let inner = blk.inner(strip);
        f.render_widget(blk, strip);

        let cells = inner.width as usize;
        let tl = self.store.timeline(&mask, lo, hi, cells);
        let spans: Vec<Span> = tl
            .iter()
            .map(|c| match c {
                Some(id) => Span::styled("█", st(app_color(self.store.class_name(*id)))),
                None => Span::styled("·", st(EMPTY)),
            })
            .collect();
        let strip_line = Line::from(spans);

        let mut ruler = vec![' '; cells];
        for h in (0..24).step_by(3) {
            let pos = h * cells / 24;
            for (i, ch) in format!("{h:02}").chars().enumerate() {
                if pos + i < cells {
                    ruler[pos + i] = ch;
                }
            }
        }
        let mut legend = vec![Span::raw("")];
        for a in apps.iter().take(6) {
            let name = self.store.class_name(a.class);
            legend.push(Span::styled("● ", st(app_color(name))));
            legend.push(Span::styled(
                format!("{} {}   ", trunc(name, 14), fmt_dur(a.secs)),
                st(DIM),
            ));
        }
        let p = Paragraph::new(vec![
            strip_line.clone(),
            strip_line,
            Line::from(Span::styled(ruler.into_iter().collect::<String>(), st(DIM))),
            Line::raw(""),
            Line::from(legend),
        ]);
        f.render_widget(p, inner);

        // focus log
        let n = lower.height.saturating_sub(2) as usize;
        let recent = self.store.recent(&mask, lo, hi, n);
        let w = lower.width.saturating_sub(2) as usize;
        let mut lines = Vec::new();
        for s in &recent {
            let name = self.store.class_name(s.class);
            let dur = fmt_dur(s.end - s.start);
            let title_w = w.saturating_sub(10 + 16 + 9);
            lines.push(Line::from(vec![
                Span::styled(format!("{}  ", local_fmt(s.start, "%H:%M:%S")), st(DIM)),
                Span::styled(format!("{:<15} ", trunc(name, 15)), st(app_color(name))),
                Span::styled(
                    format!("{:<title_w$}", trunc(self.store.title_name(s.title), title_w)),
                    st(TXT),
                ),
                Span::styled(format!("{dur:>8}"), st(DIM)),
            ]));
        }
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(" no activity on this day  (← → change day)", st(DIM))));
        }
        f.render_widget(Paragraph::new(lines).block(panel("Focus log · newest first")), lower);
    }

    // ----------------------------------------------------------- trends ---

    fn trends_tab(&mut self, f: &mut Frame, area: Rect) {
        let mask = self.store.mask(&self.filter());
        let today = Local::now().date_naive();
        let d14 = Days::new(today - chrono::Duration::days(13), 14);
        let d30 = Days::new(today - chrono::Duration::days(29), 30);
        let daily = self.store.daily(&mask, &d14);
        let heat = self.store.heat(&mask, &d30);

        let [top, bottom] =
            Layout::vertical([Constraint::Percentage(45), Constraint::Min(6)]).areas(area);

        // per-day bars
        let inner_w = top.width.saturating_sub(2) as usize;
        let bw = (inner_w / 14).saturating_sub(1).clamp(1, 8) as u16;
        let bars: Vec<Bar> = daily
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let wd = d14.wday[i];
                let color = if i == 13 {
                    AMBER
                } else if wd >= 5 {
                    VIOLET
                } else {
                    ACCENT
                };
                let label = if bw >= 3 {
                    WEEKDAYS[wd].to_string()
                } else {
                    d14.dates[i].format("%d").to_string()
                };
                Bar::default()
                    .value((*s / 60) as u64)
                    .label(Line::from(label))
                    .style(st(color))
                    .value_style(Style::new().fg(Color::Black).bg(color))
            })
            .collect();
        let avg = daily.iter().sum::<i64>() / 14;
        f.render_widget(
            BarChart::default()
                .block(panel(&format!(
                    "Last 14 days · minutes/day · avg {} · amber = today, violet = weekend",
                    fmt_dur(avg)
                )))
                .data(BarGroup::default().bars(&bars))
                .bar_width(bw)
                .bar_gap(1)
                .label_style(st(DIM)),
            top,
        );

        // weekday × hour heatmap
        let max = heat.iter().flatten().copied().max().unwrap_or(0).max(1);
        let mut peak = (0usize, 0usize, 0i64);
        for (d, row) in heat.iter().enumerate() {
            for (h, v) in row.iter().enumerate() {
                if *v > peak.2 {
                    peak = (d, h, *v);
                }
            }
        }
        let mut lines = Vec::new();
        let mut head = String::from("     ");
        for h in (0..24).step_by(3) {
            head.push_str(&format!("{:<6}", format!("{h:02}")));
        }
        lines.push(Line::from(Span::styled(head, st(DIM))));
        for (d, row) in heat.iter().enumerate() {
            let mut spans = vec![Span::styled(format!(" {}  ", WEEKDAYS[d]), st(DIM))];
            for v in row {
                let t = *v as f64 / max as f64;
                let c = if *v == 0 { EMPTY } else { heat_color(0.15 + t * 0.85) };
                spans.push(Span::styled("██", st(c)));
            }
            lines.push(Line::from(spans));
        }
        let mut legend = vec![Span::styled("  less ", st(DIM))];
        for i in 0..8 {
            legend.push(Span::styled("██", st(heat_color(i as f64 / 7.0))));
        }
        legend.push(Span::styled(" more", st(DIM)));
        if peak.2 > 0 {
            legend.push(Span::styled(
                format!("     peak: {} {:02}:00", WEEKDAYS[peak.0], peak.1),
                st(AMBER),
            ));
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(legend));
        f.render_widget(
            Paragraph::new(lines).block(panel("Weekday × hour · last 30 days")),
            bottom,
        );
    }
}

// ---------------------------------------------------------------- tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    fn fake_log(dir: &std::path::Path) {
        std::fs::create_dir_all(dir.join("hyprtime")).unwrap();
        let now = now_secs();
        let apps = [
            ("kitty", "~/projects/wpm — nvim"),
            ("firefox", "YouTube - Mozilla Firefox"),
            ("firefox", "Physics notes - Docs"),
            ("Minecraft", "Minecraft 1.21"),
            ("org.pwmt.zathura", "fsc-physics.pdf"),
            ("discord", "#general - Discord"),
        ];
        let mut t = now - 12 * 86400;
        let mut i = 0u64;
        let mut s = String::new();
        while t < now - 90 {
            if (t / 3600) % 24 < 3 {
                t += 3 * 3600;
            }
            let a = apps[(i as usize * 7 + i as usize / 3) % apps.len()];
            let d = 40 + ((i * 37) % 1500) as i64;
            s.push_str(&format!("{}\t{}\t{}\t{}\t{}\n", t, t + d, 1000 + i / 4, a.0, a.1));
            t += d + ((i * 13) % 900) as i64;
            i += 1;
        }
        std::fs::write(dir.join("hyprtime/log.tsv"), s).unwrap();
        std::fs::write(
            dir.join("hyprtime/current.tsv"),
            format!("{}\t{}\t{}\t{}\n", now - 75, 999999, "kitty", "~/projects/wpm — nvim"),
        )
        .unwrap();
    }

    #[test]
    fn renders_every_tab_at_every_size() {
        let dir = std::env::temp_dir().join(format!("hyprtime-test-{}", std::process::id()));
        fake_log(&dir);
        std::env::set_var("XDG_DATA_HOME", &dir);
        let mut app = App::new();
        for (w, h) in [(140u16, 44u16), (100, 30), (80, 24), (50, 12), (20, 6)] {
            for tab in 0..5 {
                for period in [0usize, 2, 4] {
                    app.tab = tab;
                    app.period = period;
                    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                    term.draw(|f| app.draw(f)).unwrap();
                    if w == 140 && period == 2 {
                        println!("===== tab {} ({}x{}) =====\n{}", tab, w, h, term.backend());
                    }
                }
            }
        }
        // filters must not panic either
        app.text = "fire".into();
        app.class = Some("firefox".into());
        app.tab = 2;
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        app.class = Some("does-not-exist".into());
        term.draw(|f| app.draw(f)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

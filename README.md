# hyprtime

Per-window screen time for [Hyprland](https://hyprland.org/), with a terminal dashboard.

hyprtime runs a small background daemon that listens to Hyprland's event socket and records which window has focus and for how long. The dashboard reads that record and shows totals by app and by window, a timeline of each day, and trends over the last weeks.

Nothing leaves your machine. There is no network access and no account.

## Requirements

- Hyprland (hyprtime reads its IPC sockets)
- Rust and Cargo, to build
- Optional: [hypridle](https://github.com/hyprwm/hypridle), so that idle time is not counted as screen time

## Install

```bash
cargo install --path .
```

This puts `hyprtime` in `~/.cargo/bin`. Make sure that folder is in your `PATH`.

## Start the daemon with Hyprland

Add this line to your Hyprland config (`~/.config/hypr/hyprland.conf`):

```conf
exec-once = hyprtime daemon
```

Only one daemon runs at a time. Starting a second one exits with a message.

## Idle detection (optional)

If you use hypridle, tell hyprtime when you step away and when you come back. In `hypridle.conf`, add the commands to your listeners:

```conf
listener {
    timeout = 300
    on-timeout = hyprtime idle
    on-resume = hyprtime active
}
```

While idle, time is not counted toward any window.

## Commands

```
hyprtime            open the dashboard
hyprtime daemon     run the tracker (start it from Hyprland)
hyprtime idle       tell the daemon the user went idle
hyprtime active     tell the daemon the user is back
hyprtime help       show help
```

## Dashboard

The dashboard has five views: **Overview**, **Apps**, **Windows**, **Timeline**, and **Trends**.

| Key | Action |
|---|---|
| `Tab` / `Shift+Tab`, or `1`-`5` | Switch view |
| `↑` / `↓` or `j` / `k` | Move selection |
| `PageUp` / `PageDown` | Move 10 rows |
| `Enter` (Apps view) | Show the windows of the selected app |
| `p` / `P` | Next / previous period: today, yesterday, 7, 30, or 90 days |
| `s` | Change sort order: time, name, or recent |
| `/` | Filter by text (app or title). `Enter` applies, `Esc` clears |
| `←` / `→` | Previous / next day (Timeline view) |
| `Esc` | Clear filters |
| `q` | Quit |

## Data and privacy

Data is stored in `$XDG_DATA_HOME/hyprtime` (default `~/.local/share/hyprtime`):

- `log.tsv`: one line per finished focus segment, with start time, end time, window id, app class, and window title.
- `current.tsv`: the segment that is open right now, refreshed every 30 seconds.

Things to know:

- **Window titles are saved.** Titles can contain sensitive text, such as document names or page titles. Titles are cut to 200 characters. If you do not want them saved, delete the title column from your log, or do not use hyprtime on a shared machine.
- **History is kept for 91 days.** Older entries are removed each time the daemon starts.
- **Deleting your data** means deleting the `hyprtime` folder in the data directory above. The daemon creates it again on the next start.

## Notes

- The daemon waits on Hyprland's event socket, so it uses almost no CPU while you work.
- A segment is only recorded when the window changes, its title changes, or you go idle. Segments shorter than one second are dropped.
- If the daemon stops unexpectedly, the last open segment is closed at its last heartbeat the next time it starts.

## License

MIT. See [LICENSE](LICENSE).

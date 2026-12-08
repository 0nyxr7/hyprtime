mod daemon;
mod store;
mod ui;

const HELP: &str = "\
hyprtime - per-window screen time for Hyprland

usage:
  hyprtime            open the dashboard (TUI)
  hyprtime daemon     run the tracker (start it from Hyprland: exec-once = hyprtime daemon)
  hyprtime idle       tell the daemon the user went idle  (for hypridle on-timeout)
  hyprtime active     tell the daemon the user is back    (for hypridle on-resume)

data lives in $XDG_DATA_HOME/hyprtime (default ~/.local/share/hyprtime)
";

fn main() {
    let arg = std::env::args().nth(1);
    let res = match arg.as_deref() {
        None | Some("tui") => ui::run(),
        Some("daemon") => daemon::run(),
        Some("idle") => daemon::send("idle"),
        Some("active") => daemon::send("active"),
        Some("-h") | Some("--help") | Some("help") => {
            print!("{HELP}");
            Ok(())
        }
        Some(other) => {
            eprintln!("hyprtime: unknown command '{other}'\n");
            eprint!("{HELP}");
            std::process::exit(2);
        }
    };
    if let Err(e) = res {
        eprintln!("hyprtime: {e}");
        std::process::exit(1);
    }
}

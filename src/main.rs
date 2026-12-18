mod app;
mod input;
mod kitty;
mod render;
mod spinner;

use std::io::{self, Stdout, Write};
use std::time::{Duration, Instant};

use crossterm::{
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
        EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use ratatui::{backend::CrosstermBackend, Terminal};

use app::App;
use input::{Input, Reader};
use kitty::{KittyRenderer, Pose};
use spinner::{render_help_popup, SpinnerWidget};

/// DEC mode 2033: the terminal tells us when we're hidden, so we can stop
/// drawing (e.g. in a background tab).
const VISIBILITY_REPORTS_ON: &[u8] = b"\x1b[?2033h";
const VISIBILITY_REPORTS_OFF: &[u8] = b"\x1b[?2033l";

fn restore_terminal() -> io::Result<()> {
    let mut stdout = io::stdout();
    let _ = stdout.write_all(VISIBILITY_REPORTS_OFF);
    disable_raw_mode()?;
    execute!(stdout, LeaveAlternateScreen)?;
    execute!(stdout, crossterm::cursor::Show)?;
    Ok(())
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore_terminal();
    }
}

/// Whether to try the Kitty graphics renderer at all. It pre-renders and
/// uploads ~100-200MB of frames, which only works well in a local terminal
/// with a generous image cache (Ghostty, Kitty). Rex keeps a much smaller
/// cache and relays everything through a server, and over SSH the upload
/// is far too slow, so those get half-blocks unless `--kitty` forces it.
fn want_kitty(args: &[String]) -> bool {
    if args.iter().any(|a| a == "--halfblock") {
        return false;
    }
    if args.iter().any(|a| a == "--kitty") {
        return true;
    }
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    let rex = set("REX_BLOCK")
        || set("REX_SERVER")
        || std::env::var("TERM_PROGRAM").is_ok_and(|v| v.eq_ignore_ascii_case("rex"));
    let remote = set("SSH_CONNECTION") || set("SSH_TTY");
    !(rex || remote)
}

const HELP: &str = concat!(
    "terminal-spinner ",
    env!("CARGO_PKG_VERSION"),
    "
A fidget spinner for your terminal.

USAGE:
    terminal-spinner [OPTIONS]

OPTIONS:
        --kitty        Use the high-res Kitty graphics renderer even in Rex or over SSH
        --halfblock    Use the half-block renderer (works in any true-color terminal)
    -h, --help         Print this help and exit
    -V, --version      Print the version and exit

By default the Kitty renderer is used in local terminals that support Kitty
graphics animation (Ghostty 1.4+, Kitty), and half-blocks everywhere else.

CONTROLS:
    Left/Right         Accelerate spin left / right
    Space              Hard stop
    ?                  Toggle the help popup
    q, Esc, Ctrl+C     Quit
"
);

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    for arg in &args {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("terminal-spinner {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--kitty" | "--halfblock" => {}
            other => {
                eprintln!(
                    "terminal-spinner: unknown option '{other}'\n\nTry 'terminal-spinner --help'."
                );
                std::process::exit(2);
            }
        }
    }
    let force_halfblock = !want_kitty(&args);

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal();
        default_hook(info);
    }));

    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let _guard = TerminalGuard;

    let mut reader = Reader::new()?;
    let kitty = if cfg!(unix) && !force_halfblock && kitty::detect(&mut reader, &mut io::stdout())?
    {
        Some(KittyRenderer::new())
    } else {
        None
    };
    if cfg!(unix) {
        io::stdout().write_all(VISIBILITY_REPORTS_ON)?;
    }

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    run_app(&mut terminal, &mut reader, kitty)
}

fn run_app(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    reader: &mut Reader,
    mut kitty: Option<KittyRenderer>,
) -> io::Result<()> {
    let mut app = App::new();
    let mut visible = true;
    // Ticks run on a fixed schedule so frames come out evenly spaced.
    let mut next_tick = Instant::now();
    // Kitty graphics commands, written after each ratatui draw.
    let mut out = Vec::new();
    let mut stdout = io::stdout();

    while app.running {
        if let Some(k) = kitty.as_mut() {
            // No pixel size, or the terminal keeps rejecting our images:
            // fall back to half-blocks.
            if !k.sync_geometry(&mut out) || k.failed() {
                kitty.take().unwrap().shutdown(&mut out);
            }
        }

        if visible {
            execute!(stdout, BeginSynchronizedUpdate)?;
            terminal.draw(|frame| {
                let area = frame.area();
                if kitty.is_none() {
                    frame.render_widget(
                        SpinnerWidget::new(app.angle, app.is_rainbow(), app.rainbow_phase),
                        area,
                    );
                }
                if app.show_help {
                    let renderer = if kitty.is_some() {
                        "Kitty graphics"
                    } else {
                        "half-block"
                    };
                    render_help_popup(frame, area, renderer);
                }
            })?;
            if let Some(k) = kitty.as_mut() {
                let pose = Pose {
                    angle: app.angle,
                    omega: app.omega,
                    rainbow: app.is_rainbow(),
                    rainbow_phase: app.rainbow_phase,
                };
                k.draw(&pose, app.show_help, &mut out);
            }
            stdout.write_all(&out)?;
            execute!(stdout, EndSynchronizedUpdate)?;
        } else if let Some(k) = kitty.as_mut() {
            k.idle(&mut out);
            stdout.write_all(&out)?;
            stdout.flush()?;
        }
        out.clear();

        // Kitty frames are ~25 byte commands, so match 120Hz displays.
        // Half-block frames repaint the whole screen; keep those at 60Hz.
        let tick_rate = match (visible, kitty.is_some()) {
            (false, _) => Duration::from_millis(100),
            (true, true) => Duration::from_micros(8_333),
            (true, false) => Duration::from_micros(16_667),
        };
        next_tick += tick_rate;
        let now = Instant::now();
        if next_tick < now {
            // Fell behind (e.g. a slow upload): don't try to catch up.
            next_tick = now + tick_rate;
        }

        // Handle input until the next tick is due.
        while let Some(timeout) = next_tick.checked_duration_since(Instant::now()) {
            for event in reader.poll(timeout)? {
                match event {
                    Input::Key(code, modifiers) => app.on_key(code, modifiers),
                    Input::Visible(v) => visible = v,
                    Input::Graphics { id, message } => {
                        if let Some(k) = kitty.as_mut() {
                            k.on_response(id, &message, &mut out);
                        }
                    }
                    Input::DeviceAttributes => {}
                }
            }
            if !app.running {
                break;
            }
        }

        let dt = app.last_tick.elapsed().as_secs_f64();
        app.last_tick = Instant::now();
        app.tick(dt);
    }

    if let Some(k) = kitty {
        k.shutdown(&mut out);
    }
    stdout.write_all(&out)?;
    stdout.flush()
}

mod composer;
mod platform;
mod reply;
mod store;

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Once;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use image::RgbaImage;
use serde::Serialize;

use composer::{Composer, Mic, Overlays};
use platform::App;
use store::{Snapshot, Store, Task};

/// Control ChatGPT Skydive from the terminal.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show what Skydive is doing
    Status {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Give Skydive a command, starting it if needed
    ///
    /// While Skydive is working, the command steers the current task.
    Send {
        /// What Skydive should do
        text: String,
        /// Wait until Skydive finishes, then print its reply
        #[arg(short, long)]
        wait: bool,
        /// Stop waiting after this many seconds; Skydive keeps working
        #[arg(long, requires = "wait", value_parser = clap::value_parser!(u64).range(1..))]
        timeout: Option<u64>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Print Skydive's reply to the last command
    ///
    /// Reads the text Skydive has on screen, so a cleared reply cannot be read again.
    Read {
        /// Include text from before the last `sdctl send`
        #[arg(long)]
        all: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Turn the microphone on or off
    ///
    /// While it is on, Skydive sends what it hears to OpenAI, which counts toward your usage.
    /// Turning it on starts Skydive if needed. Turning it off does not stop the current task.
    Mic {
        switch: Switch,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Switch {
    On,
    Off,
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Status { json } => status(json),
        Command::Send {
            text,
            wait,
            timeout,
            json,
        } => send(text.trim(), wait, timeout, json),
        Command::Read { all, json } => read(all, json),
        Command::Mic { switch, json } => mic(switch == Switch::On, json),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            note(&format!("{error:#}"));
            ExitCode::FAILURE
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    NotRunning,
    Idle,
    Working,
    Paused,
}

#[derive(Serialize)]
struct Status {
    state: State,
    pid: Option<i32>,
    version: Option<String>,
    session: Option<i64>,
    connected: bool,
    mic: Option<Mic>,
    task: Option<Task>,
    draft: Option<String>,
    notices: Vec<String>,
}

fn status(json: bool) -> Result<()> {
    let status = current_status()?;
    if json {
        return print_json(&status);
    }
    print_status(&status);
    Ok(())
}

fn current_status() -> Result<Status> {
    let app = platform::running();
    let composer = app.as_ref().and_then(|app| {
        Composer::new(app.pid)
            .and_then(|composer| composer.state())
            .unwrap_or_else(|error| {
                note(&format!("cannot read Skydive's window: {error:#}"));
                None
            })
    });
    // After the composer, so that a title shown there is already stored.
    let snapshot = match &app {
        Some(app) => Store::in_use(app)?
            .map(|store| store.snapshot())
            .transpose()?,
        None => store::latest(&platform::task_root()?)?,
    };

    let unfinished = snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.unfinished().is_some());
    let connected = app.as_ref().is_some_and(|app| {
        snapshot.as_ref().and_then(|snapshot| snapshot.connected) == Some(app.pid)
    });
    let submitting = snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.pending_submissions > 0);
    let state = if app.is_none() {
        State::NotRunning
    } else if submitting
        || composer.as_ref().is_some_and(|composer| composer.working)
        || (unfinished && connected)
    {
        State::Working
    } else if unfinished {
        State::Paused
    } else {
        State::Idle
    };
    let mic = match &app {
        Some(_) => composer.as_ref().and_then(|composer| composer.mic),
        None => Some(Mic::Off),
    };
    let (draft, mut notices) = composer
        .map(|composer| (composer.draft, composer.notices))
        .unwrap_or_default();
    notices.retain(|notice| {
        !snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.has_title(notice))
    });
    Ok(Status {
        state,
        connected,
        mic,
        session: snapshot.as_ref().map(|snapshot| snapshot.session),
        task: snapshot.as_ref().and_then(current_task),
        pid: app.as_ref().map(|app| app.pid),
        version: app.and_then(|app| app.version),
        draft: draft.filter(|draft| !draft.is_empty()),
        notices,
    })
}

fn print_status(status: &Status) {
    let state = match status.state {
        State::NotRunning => "not running",
        State::Idle => "idle",
        State::Working => "working",
        State::Paused => "paused",
    };
    println!("state:   {state}");
    if let Some(pid) = status.pid {
        println!(
            "app:     pid {pid}, version {}",
            status.version.as_deref().unwrap_or("unknown")
        );
    }
    if let Some(session) = status.session {
        println!(
            "session: {session}{}",
            if status.connected { " (connected)" } else { "" }
        );
    }
    if let Some(mic) = status.mic.filter(|_| status.pid.is_some()) {
        println!("mic:     {}", mic_name(mic));
    }
    if let Some(task) = &status.task {
        println!(
            "task:    #{} {}, {}",
            task.id,
            outcome(task),
            ago(task.changed.unwrap_or(task.created))
        );
        for line in std::iter::once(task.title.as_str())
            .filter(|title| !title.is_empty())
            .chain(task.request.lines())
        {
            println!("         {line}");
        }
    }
    if let Some(draft) = &status.draft {
        println!("draft:   {draft}");
    }
    for notice in &status.notices {
        println!("notice:  {notice}");
    }
}

fn mic_name(mic: Mic) -> &'static str {
    match mic {
        Mic::Off => "off",
        Mic::Connecting => "connecting",
        Mic::On => "on",
    }
}

fn outcome(task: &Task) -> String {
    match &task.reason {
        Some(reason) => format!("{} ({reason})", task.state),
        None => task.state.clone(),
    }
}

fn ago(timestamp: f64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    match (now - timestamp).max(0.0) as u64 {
        seconds @ 0..60 => format!("{seconds}s ago"),
        seconds @ 60..3600 => format!("{}m ago", seconds / 60),
        seconds @ 3600..86400 => format!("{}h ago", seconds / 3600),
        seconds => format!("{}d ago", seconds / 86400),
    }
}

fn send(request: &str, wait: bool, timeout: Option<u64>, json: bool) -> Result<()> {
    if request.is_empty() {
        bail!("the command is empty");
    }
    let app = match platform::running() {
        Some(app) => app,
        None => start()?,
    };
    let composer = Composer::new(app.pid)?;

    let before = composer.overlays()?;
    if wait {
        // Prepares text recognition, which can take longer than the reply stays on screen.
        new_text(&before, &Overlays::new())?;
    }
    open_composer(&app, &composer)?;
    let store = Store::in_use(&app)?
        .context("Skydive has no task database open; finish its setup in the app first")?;
    let last_task = store.snapshot()?.tasks.first().map_or(0, |task| task.id);
    composer.submit(request)?;
    let before = match composer.overlays() {
        Ok(after) => fuller(before, after),
        Err(_) => before,
    };
    if let Err(error) = save_baseline(&app, &before) {
        note(&format!(
            "`sdctl read` will include older replies: {error:#}"
        ));
    }

    let accepted = poll(
        Some(Duration::from_secs(30)),
        Duration::from_millis(200),
        || {
            Ok(store
                .snapshot()?
                .tasks
                .into_iter()
                .rfind(|task| task.id > last_task && task.request.trim() == request))
        },
    )?;
    let Some(accepted) = accepted else {
        let notices = composer
            .state()?
            .map(|state| state.notices.join("; "))
            .unwrap_or_default();
        bail!(
            "Skydive did not confirm the command; check `sdctl status` before sending it again. {notices}"
        );
    };
    if !wait {
        if json {
            return print_json(&Reply {
                task: Some(accepted),
                reply: None,
            });
        }
        println!("#{} accepted", accepted.id);
        return Ok(());
    }

    let task = wait_until_done(
        &accepted,
        &app,
        &store,
        &composer,
        timeout.map(Duration::from_secs),
    )?;
    let reply = settled_reply(&composer, &before)?;
    let cut_short = task
        .cut_short()
        .map(|reason| format!("#{} ended early: {reason}", task.id));
    if json {
        print_json(&Reply {
            task: Some(task),
            reply,
        })?;
    } else if let Some(reply) = reply {
        println!("{reply}");
    } else if cut_short.is_none() {
        note(&format!(
            "#{} {}, no text reply on screen",
            task.id,
            outcome(&task)
        ));
    }
    cut_short.map_or(Ok(()), |message| bail!(message))
}

fn open_composer(app: &App, composer: &Composer) -> Result<()> {
    // Repeated, because Skydive ignores it while starting.
    for _ in 0..10 {
        platform::reopen(app)?;
        if poll(
            Some(Duration::from_secs(2)),
            Duration::from_millis(200),
            || Ok(composer.state()?.filter(|state| state.draft.is_some())),
        )?
        .is_some()
        {
            return Ok(());
        }
    }
    bail!(
        "Skydive's text field did not open; unlock the screen, or finish Skydive's setup in the app"
    )
}

#[derive(Serialize)]
struct MicReport {
    mic: Mic,
}

fn mic(on: bool, json: bool) -> Result<()> {
    let target = if on { Mic::On } else { Mic::Off };
    match platform::running() {
        Some(app) => switch_mic(&app, target)?,
        None if on => switch_mic(&start()?, target)?,
        None => {}
    }
    if !on {
        platform::reset_input_mode()
            .context("the microphone is off, but may turn on when Skydive opens again")?;
    }
    if json {
        return print_json(&MicReport { mic: target });
    }
    println!("microphone {}", mic_name(target));
    Ok(())
}

fn switch_mic(app: &App, target: Mic) -> Result<()> {
    let composer = Composer::new(app.pid)?;
    let on = target == Mic::On;
    let mut acted: Option<Instant> = None;
    let mut last = None;
    let switched = poll(
        Some(Duration::from_secs(60)),
        Duration::from_millis(200),
        || {
            last = composer.state()?.and_then(|state| state.mic);
            if last == Some(target) {
                return Ok(Some(()));
            }
            // Skydive can keep the microphone captured when a connection is cancelled, so it has
            // to finish connecting before it is turned off.
            if last != Some(Mic::Connecting)
                && acted.is_none_or(|at| at.elapsed() >= Duration::from_secs(2))
            {
                let buttons: &[&str] = if on {
                    &["Speak to Skydive", "Unmute microphone"]
                } else if is_idle(app, &composer)? {
                    &["Stop Skydive"]
                } else {
                    &["Mute microphone"]
                };
                if !composer.press(buttons)? {
                    open_composer(app, &composer)?;
                    composer.press(buttons)?;
                }
                acted = Some(Instant::now());
            }
            Ok(None)
        },
    )?;
    if switched.is_some() {
        if !on {
            release_mic(app, &composer)?;
        }
        return Ok(());
    }
    match last {
        Some(Mic::Connecting) => bail!(
            "Skydive is still connecting the microphone and may start listening; check `sdctl status`"
        ),
        _ if on => bail!(
            "the microphone did not turn on; check that Skydive may use it in System Settings"
        ),
        _ => bail!("the microphone may still be on; mute it in Skydive"),
    }
}

/// Muting can leave the microphone captured. Stopping frees it, but also ends the current task.
fn release_mic(app: &App, composer: &Composer) -> Result<()> {
    if is_idle(app, composer)? {
        composer.press(&["Stop Skydive"])?;
    } else {
        note(
            "Skydive is muted, but macOS may show the microphone in use; run `sdctl mic off` again after the task",
        );
    }
    Ok(())
}

fn is_idle(app: &App, composer: &Composer) -> Result<bool> {
    let working = composer.state()?.is_some_and(|state| state.working);
    let snapshot = Store::in_use(app)?
        .map(|store| store.snapshot())
        .transpose()?;
    Ok(!working
        && snapshot.is_none_or(|snapshot| {
            snapshot.pending_submissions == 0 && snapshot.unfinished().is_none()
        }))
}

fn start() -> Result<App> {
    platform::launch()?;
    poll(
        Some(Duration::from_secs(30)),
        Duration::from_millis(200),
        || Ok(platform::running()),
    )?
    .context("Skydive did not start; open it once from the ChatGPT sidebar")
}

/// Waits until no task is left, because a follow-up counts as done as soon as Skydive merges it
/// into the running task. Returns the task that was cut short, if any, or else `sent`.
fn wait_until_done(
    sent: &Task,
    app: &App,
    store: &Store,
    composer: &Composer,
    timeout: Option<Duration>,
) -> Result<Task> {
    let id = sent.id;
    // Titles change during a task, so earlier ones count too.
    let mut known = HashSet::new();
    poll(timeout, Duration::from_secs(1), || {
        if platform::running().is_none_or(|now| now.pid != app.pid) {
            bail!("Skydive quit or restarted before finishing #{id}");
        }
        let notices = composer
            .state()?
            .map(|state| state.notices)
            .unwrap_or_default();
        let snapshot = store.snapshot()?;
        known.extend(snapshot.tasks.iter().map(|task| task.title.clone()));
        for notice in notices {
            if !known.contains(&notice) {
                note(&notice);
                known.insert(notice);
            }
        }
        if snapshot.pending_submissions > 0 || snapshot.unfinished().is_some() {
            return Ok(None);
        }
        let cut_short =
            |task: &&Task| task.changed >= Some(sent.created) && task.cut_short().is_some();
        let task = snapshot
            .tasks
            .iter()
            .find(cut_short)
            .or(snapshot.tasks.iter().find(|task| task.id == id));
        Ok(task.cloned())
    })?
    .with_context(|| {
        format!("Skydive is still working on #{id}; use `sdctl status` and `sdctl read` later")
    })
}

/// Skydive draws the reply up to a few seconds after the task is done and types it out with short
/// pauses, so this waits until it stays the same. Not only by time, because reading can be slow.
fn settled_reply(composer: &Composer, before: &Overlays) -> Result<Option<String>> {
    let start = Instant::now();
    let mut last = String::new();
    let mut changed = start;
    let mut reads = 0;
    while reads < 4 || start.elapsed() < Duration::from_secs(10) {
        reads += 1;
        let current = new_text(&composer.overlays()?, before)?;
        if !current.is_empty() {
            if current != last {
                last = current;
                changed = Instant::now();
            } else if changed.elapsed() >= Duration::from_secs(2) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    Ok(Some(last).filter(|last| !last.is_empty()))
}

fn read(all: bool, json: bool) -> Result<()> {
    let app = platform::running().context("Skydive is not running")?;
    let composer = Composer::new(app.pid)?;
    let before = if all {
        Overlays::new()
    } else {
        load_baseline(&app)?
    };
    let mut now = composer.overlays()?;
    let mut reply = new_text(&now, &before)?;
    for _ in 0..4 {
        if !reply.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
        now = composer.overlays()?;
        reply = new_text(&now, &before)?;
    }
    let snapshot = Store::in_use(&app)?
        .map(|store| store.snapshot())
        .transpose()?;
    if snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.unfinished().is_some())
    {
        note("Skydive is still working; the reply may be incomplete");
    }

    if json {
        let reply = Some(reply).filter(|reply| !reply.is_empty());
        return print_json(&Reply {
            task: snapshot.as_ref().and_then(current_task),
            reply,
        });
    }
    if !reply.is_empty() {
        println!("{reply}");
    } else if !before.is_empty() && !new_text(&now, &Overlays::new())?.is_empty() {
        bail!("no reply to the last command on screen; `sdctl read --all` shows older text");
    } else {
        bail!("Skydive has no text on screen");
    }
    Ok(())
}

fn new_text(now: &Overlays, before: &Overlays) -> Result<String> {
    let texts: Vec<String> = explain_delay(|| {
        now.iter()
            .map(|(display, capture)| reply::read(capture, before.get(display)))
            .collect::<Result<_>>()
    })?;
    Ok(texts
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n"))
}

/// macOS prepares text recognition again for every new build of sdctl, which looks like a hang.
fn explain_delay<T>(work: impl FnOnce() -> T) -> T {
    static EXPLAINED: Once = Once::new();
    let (working, done) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        if done.recv_timeout(Duration::from_secs(5)) == Err(RecvTimeoutError::Timeout) {
            EXPLAINED.call_once(|| {
                note(
                    "reading the screen takes longer than usual; the first time after installing or updating sdctl, macOS needs about a minute to prepare text recognition",
                );
            });
        }
    });
    let result = work();
    drop(working);
    result
}

/// Skydive hides its notes for a moment when another app comes to the front.
fn fuller(mut first: Overlays, second: Overlays) -> Overlays {
    let drawn = |capture: &RgbaImage| capture.pixels().filter(|pixel| pixel[3] > 0).count();
    for (display, capture) in second {
        if first.get(&display).map_or(0, drawn) <= drawn(&capture) {
            first.insert(display, capture);
        }
    }
    first
}

fn save_baseline(app: &App, before: &Overlays) -> Result<()> {
    let baselines = platform::cache_dir()?.join("baseline");
    if baselines.exists() {
        std::fs::remove_dir_all(&baselines)?;
    }
    let directory = baseline_dir(app)?;
    std::fs::create_dir_all(&directory)?;
    for (display, capture) in before {
        capture.save(directory.join(format!(
            "{}.png",
            display.map(|side| side.to_string()).join("_")
        )))?;
    }
    Ok(())
}

fn load_baseline(app: &App) -> Result<Overlays> {
    let directory = baseline_dir(app)?;
    if !directory.exists() {
        return Ok(Overlays::new());
    }
    let mut overlays = Overlays::new();
    for file in std::fs::read_dir(directory)? {
        let path = file?.path();
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let sides: Vec<i64> = name
            .split('_')
            .filter_map(|side| side.parse().ok())
            .collect();
        if let Ok(display) = sides.try_into() {
            overlays.insert(display, image::open(&path)?.into_rgba8());
        }
    }
    Ok(overlays)
}

fn baseline_dir(app: &App) -> Result<PathBuf> {
    Ok(platform::cache_dir()?
        .join("baseline")
        .join(app.pid.to_string()))
}

#[derive(Serialize)]
struct Reply {
    task: Option<Task>,
    reply: Option<String>,
}

fn current_task(snapshot: &Snapshot) -> Option<Task> {
    snapshot.unfinished().or(snapshot.tasks.first()).cloned()
}

fn poll<T>(
    limit: Option<Duration>,
    interval: Duration,
    mut body: impl FnMut() -> Result<Option<T>>,
) -> Result<Option<T>> {
    let start = Instant::now();
    loop {
        if let Some(value) = body()? {
            return Ok(Some(value));
        }
        if limit.is_some_and(|limit| start.elapsed() >= limit) {
            return Ok(None);
        }
        std::thread::sleep(interval);
    }
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn note(message: &str) {
    eprintln!("sdctl: {}", message.trim_end());
}

# sdctl

Control [ChatGPT Skydive](https://learn.chatgpt.com/docs/features/skydive) from the terminal: see what it is doing, give it commands, read its replies, and turn its microphone on or off.

```console
$ sdctl send --wait "Open Calculator and work out 128 × 46. Tell me the result as text."
5,888
```

sdctl is an unofficial tool. It is not affiliated with or endorsed by OpenAI, and it relies on parts of Skydive that are not a public API, so a Skydive update can break it.

## Requirements

- A Mac with Apple silicon and the ChatGPT desktop app, with Skydive set up in it. Skydive itself needs macOS 26 or later and an eligible plan.
- [cua-driver](https://cua.ai/docs/cua-driver), which sdctl uses to reach Skydive's window. It holds the Accessibility and Screen Recording permissions, so your terminal does not need them.

Tested with Skydive 26.1222 on macOS 27. Windows is not supported yet.

## Install

Set up cua-driver first:

```sh
/bin/bash -c "$(curl -fsSL https://cua.ai/driver/install.sh)"
cua-driver permissions grant
```

Then install the latest [release](https://github.com/am2rican5/sdctl/releases) to `~/.local/bin`, which has to be on your `PATH`:

```sh
mkdir -p ~/.local/bin
curl -fsSL https://github.com/am2rican5/sdctl/releases/latest/download/sdctl-aarch64-apple-darwin.tar.gz | tar -xz -C ~/.local/bin sdctl
```

The binary is not notarized. If you download it with a browser instead, macOS blocks it until you run `xattr -d com.apple.quarantine sdctl`.

Or build it with Rust 1.89 or later:

```sh
cargo install --locked --git https://github.com/am2rican5/sdctl
```

Do not use `cargo install sdctl`: that name on crates.io belongs to an unrelated project.

## Usage

### Send a command

```sh
sdctl send "Turn on dark mode"              # returns once Skydive accepts the command
sdctl send --wait "Turn on dark mode"       # waits until it is done, then prints the reply
sdctl send --wait --timeout 60 "..."        # stops waiting after 60 seconds; Skydive keeps working
```

`send` starts Skydive if it is not running. While Skydive is working, the command steers the current task. The app you are using stays in front, except on a cold start, which brings up ChatGPT.

If Skydive's text field holds a draft you have not sent, `send` refuses instead of overwriting it.

### Check the status

```console
$ sdctl status
state:   working
app:     pid 80130, version 26.1222.1002638
session: 17 (connected)
mic:     off
task:    #22 active, 4s ago
         Add 1 to 60
         Clear Calculator, then add every number from 1 to 60
```

| State | Meaning |
|---|---|
| `idle` | Ready for a command |
| `working` | Working on a task |
| `paused` | A task is unfinished, but Skydive is not connected |
| `not running` | Skydive is closed |

`mic:` is `on`, `connecting` or `off`. It is left out while Skydive's text field is hidden.

Usage warnings, errors and prompts from Skydive appear as `notice:` lines. Answer them in Skydive itself; sdctl cannot approve actions.

### Read the reply

```sh
sdctl read          # the reply to the last command
sdctl read --all    # everything Skydive has on screen, including older replies
```

### Turn the microphone on or off

```sh
sdctl mic on     # returns once Skydive is listening
sdctl mic off    # returns once it has stopped listening; a running task continues
```

`mic on` starts Skydive if it is not running. The first time, macOS asks whether Skydive may use the microphone.

Skydive remembers that you used voice and starts listening again the next time it opens, also when `sdctl send` opens it. `sdctl mic off` resets that too, even while Skydive is closed.

During a task, `mic off` only mutes Skydive, and macOS may still show the microphone in use. Run it again after the task to be sure that the microphone is released.

### Scripting

Every command takes `--json`. `status` prints `state`, `pid`, `version`, `session`, `connected`, `mic`, `task`, `draft` and `notices`. `send` and `read` print `task` and `reply`. `mic` prints `mic`.

The exit status is 0 on success, 1 on failure, and 2 for invalid arguments. `send --wait` also fails when the task is cut short or the timeout passes. `read` fails when there is no new reply, unless you use `--json`, where `reply` is `null`.

## How it works

| | Source |
|---|---|
| Status | Skydive's local task database, opened read-only |
| Commands | Skydive's text field, through cua-driver |
| Replies | A capture of Skydive's own overlay window, read with Apple's on-device text recognition |
| Microphone | The microphone and Stop buttons next to Skydive's text field, through cua-driver, and Skydive's saved input mode |

Replies come from the screen because Skydive stores the conversation encrypted.

## Limitations

- A reply that has been cleared from the screen cannot be read again.
- Skydive can hide a reply when you switch to another app, and sometimes finishes without showing one. `send --wait` then says that there is no text reply. Try `sdctl read`, or ask again.
- The screen has to be unlocked to send commands or to switch the microphone.
- If you stop Skydive while it is still connecting the microphone, macOS can keep the microphone in use, even after you quit Skydive. `sdctl mic off` waits for the connection instead, so it can take a few seconds. To free a stuck microphone, log out or run `killall -9 replayd`, which also interrupts screen sharing and recording.
- Text recognition can make mistakes, mostly where Skydive draws several notes on top of each other.
- The first `send --wait` or `read` after installing or updating sdctl can take about a minute longer while macOS prepares text recognition. sdctl says so when that happens.

## Safety and privacy

Skydive controls your Mac and sends a live view of your screen to OpenAI while it works, and every command counts toward your plan's usage. While the microphone is on, it also sends what it hears, and that counts toward your usage even when nobody speaks. Press <kbd>Esc</kbd> twice to stop it.

sdctl makes no network requests of its own. It keeps one capture of Skydive's overlay per display in `~/Library/Caches/sdctl`, to tell new replies from old ones, and replaces it with every `send`.

## Development

```sh
cargo test
cargo clippy --all-targets
```

To publish a release, set the version in `Cargo.toml`, commit it, and push a matching tag such as `v0.1.0`. GitHub Actions tests, builds and publishes it.

### Porting

Everything specific to macOS is in `src/platform/macos.rs`. To support another system, add a file next to it with the same public functions and select it in `src/platform/mod.rs`.

## License

[MIT](LICENSE)

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use image::RgbaImage;
use serde::Serialize;
use serde_json::{Value, json};

use crate::platform;

const COMPOSER_TITLE: &str = "Skydive Launcher";

pub struct Composer {
    pid: i32,
    driver: Driver,
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mic {
    Off,
    Connecting,
    On,
}

pub struct ComposerState {
    /// `None` while the text field is not open.
    pub draft: Option<String>,
    pub mic: Option<Mic>,
    pub working: bool,
    pub notices: Vec<String>,
}

/// Captures of the reply overlays by the position and size of their display, which unlike window
/// IDs stay the same when Skydive recreates an overlay.
pub type Overlays = BTreeMap<[i64; 4], RgbaImage>;

struct Window {
    id: i64,
    elements: Vec<Value>,
    observations: Vec<Value>,
}

struct Field {
    window: i64,
    token: String,
    text: String,
    placeholder: String,
}

impl Window {
    fn field(&self) -> Option<Field> {
        self.elements
            .iter()
            .find(|row| row["role"] == "AXTextArea")
            .map(|row| Field {
                window: self.id,
                token: string(&row["element_token"]),
                text: string(&row["value"]),
                placeholder: string(&row["placeholder"]),
            })
    }

    fn buttons(&self) -> impl Iterator<Item = &Value> {
        self.elements.iter().filter(|row| row["role"] == "AXButton")
    }

    fn mic(&self) -> Option<Mic> {
        self.buttons().find_map(|button| {
            match (button["label"].as_str()?, button["value"].as_str()) {
                ("Speak to Skydive" | "Unmute microphone", _) => Some(Mic::Off),
                ("Expand voice input", Some("Microphone muted")) => Some(Mic::Off),
                ("Mute microphone", _) | ("Expand voice input", Some("Listening")) => Some(Mic::On),
                ("Cancel voice connection" | "Expand voice input", _) => Some(Mic::Connecting),
                _ => None,
            }
        })
    }
}

impl Composer {
    pub fn new(pid: i32) -> Result<Self> {
        Ok(Self {
            pid,
            driver: Driver::find()?,
        })
    }

    pub fn state(&self) -> Result<Option<ComposerState>> {
        Ok(self.window()?.map(|window| {
            let field = window.field();
            let of_role = |role: &'static str| {
                window
                    .observations
                    .iter()
                    .filter(move |row| row["role"] == role)
            };
            ComposerState {
                working: of_role("AXUnknown").any(|row| row["label"] == "Working"),
                // Without the text field, its placeholder cannot be told from a notice.
                notices: field.as_ref().map_or_else(Vec::new, |field| {
                    of_role("AXStaticText")
                        .filter_map(|row| row["value"].as_str())
                        .filter(|text| *text != field.placeholder)
                        .map(str::to_owned)
                        .collect()
                }),
                mic: window.mic(),
                draft: field.map(|field| field.text),
            }
        }))
    }

    /// Presses the first button that has one of these labels. Returns false if there is none.
    pub fn press(&self, labels: &[&str]) -> Result<bool> {
        let Some(window) = self.window()? else {
            return Ok(false);
        };
        let Some(button) = window.buttons().find(|button| {
            button["label"]
                .as_str()
                .is_some_and(|label| labels.contains(&label))
        }) else {
            return Ok(false);
        };
        self.driver
            .call("click", json!({ "element_token": button["element_token"] }))?;
        Ok(true)
    }

    pub fn submit(&self, text: &str) -> Result<()> {
        let field = self.field()?.context("Skydive's text field is not open")?;
        if !field.text.is_empty() {
            bail!(
                "Skydive has an unsent draft; send or clear it first: {}",
                field.text
            );
        }
        let sent = self.type_and_send(&field, text);
        if sent.is_err()
            && let Ok(Some(field)) = self.field()
            && field.text == text
        {
            self.set_text(&field, "")
                .context("could not remove the unsent command from Skydive")?;
        }
        sent
    }

    fn type_and_send(&self, field: &Field, text: &str) -> Result<()> {
        self.set_text(field, text)?;
        let field = self.field()?.context("Skydive's text field closed")?;
        if field.text != text {
            bail!("Skydive's text field did not accept the command");
        }
        // Background delivery refuses unless this window has key focus, so Return cannot land elsewhere.
        self.driver.call(
            "press_key",
            json!({ "pid": self.pid, "window_id": field.window, "element_token": field.token, "key": "return" }),
        )?;
        Ok(())
    }

    fn set_text(&self, field: &Field, text: &str) -> Result<()> {
        self.driver.call(
            "set_value",
            json!({ "element_token": field.token, "value": text }),
        )?;
        Ok(())
    }

    fn field(&self) -> Result<Option<Field>> {
        Ok(self.window()?.and_then(|window| window.field()))
    }

    fn window(&self) -> Result<Option<Window>> {
        let windows = self.windows()?;
        let Some(window) = windows
            .iter()
            .find(|window| window["title"] == COMPOSER_TITLE)
        else {
            return Ok(None);
        };
        let window = window["window_id"]
            .as_i64()
            .context("cua-driver returned a window without an ID")?;
        let query = json!({
            "pid": self.pid, "window_id": window, "include_screenshot": false,
            "full_output": true, "tree_format": "elements",
        });
        let Some(tree) = self.driver.call_window("get_window_state", query)? else {
            return Ok(None);
        };
        Ok(Some(Window {
            id: window,
            elements: rows(&tree["elements"]).to_vec(),
            observations: rows(&tree["observations"]).to_vec(),
        }))
    }

    /// The windows Skydive draws replies on are untitled, float above other apps and cover a
    /// display; the other untitled windows are small controls. The window for Skydive's own cursor
    /// looks the same, but floats higher.
    pub fn overlays(&self) -> Result<Overlays> {
        let mut captures = Overlays::new();
        let mut windows = self.windows()?;
        windows.sort_by_key(|window| window["layer"].as_i64());
        for window in windows {
            let bounds = ["x", "y", "width", "height"]
                .map(|side| window["bounds"][side].as_f64().unwrap_or_default() as i64);
            let is_overlay = window["title"] == ""
                && window["layer"].as_i64() > Some(0)
                && bounds[2] >= 640
                && bounds[3] >= 480;
            if let Some(id) = window["window_id"].as_i64().filter(|_| is_overlay)
                && !captures.contains_key(&bounds)
                && let Some(capture) = self.capture(id)?
            {
                captures.insert(bounds, capture);
            }
        }
        Ok(captures)
    }

    fn capture(&self, window: i64) -> Result<Option<RgbaImage>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("overlay.png");
        let query = json!({
            "pid": self.pid, "window_id": window, "include_accessibility_tree": false,
            "max_image_dimension": 0, "screenshot_out_file": path,
        });
        if self
            .driver
            .call_window("get_window_state", query)?
            .is_none()
        {
            return Ok(None);
        }
        let image = image::open(&path)
            .context("cannot capture Skydive's replies; check `cua-driver permissions status`")?;
        Ok(Some(image.into_rgba8()))
    }

    fn windows(&self) -> Result<Vec<Value>> {
        let list = self
            .driver
            .call("list_windows", json!({ "pid": self.pid }))?;
        Ok(rows(&list["windows"]).to_vec())
    }
}

impl Drop for Composer {
    fn drop(&mut self) {
        let _ = self.driver.call("end_session", json!({}));
    }
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

struct Driver {
    executable: PathBuf,
    session: String,
}

struct Refusal {
    code: String,
    message: String,
}

impl Driver {
    fn find() -> Result<Self> {
        let name = format!("cua-driver{}", std::env::consts::EXE_SUFFIX);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let executable = std::env::split_paths(&path)
            .chain(std::env::home_dir().map(|home| home.join(".local/bin")))
            .map(|directory| directory.join(&name))
            .find(|candidate| candidate.is_file())
            .context("cua-driver is not installed; see https://cua.ai/docs/cua-driver")?;
        Ok(Self {
            executable,
            session: format!("sdctl-{}", std::process::id()),
        })
    }

    fn call(&self, tool: &str, arguments: Value) -> Result<Value> {
        self.run(tool, arguments)?.map_err(|refusal| {
            anyhow!(
                "cua-driver refused {tool} ({}): {}",
                refusal.code,
                refusal.message
            )
        })
    }

    fn call_window(&self, tool: &str, arguments: Value) -> Result<Option<Value>> {
        match self.run(tool, arguments)? {
            Ok(value) => Ok(Some(value)),
            Err(refusal) if refusal.code == "window_id_not_found" => Ok(None),
            Err(refusal) => bail!(
                "cua-driver refused {tool} ({}): {}",
                refusal.code,
                refusal.message
            ),
        }
    }

    fn run(&self, tool: &str, mut arguments: Value) -> Result<Result<Value, Refusal>> {
        arguments["session"] = json!(self.session);
        let arguments = arguments.to_string();
        let mut output = self.execute(&[tool, &arguments])?;
        // macOS quits the idle driver when memory runs low.
        if !output.status.success() && !self.is_serving()? {
            self.serve()?;
            output = self.execute(&[tool, &arguments])?;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&output.stdout) else {
            let text = [output.stdout, output.stderr].concat();
            bail!(
                "cua-driver {tool} failed: {}",
                String::from_utf8_lossy(&text).trim()
            );
        };
        let refusal = if value["effect"] == "refused" {
            (&value["code"], &value["reason"])
        } else if value["status"] == "refused" {
            (&value["refusal"]["code"], &value["refusal"]["message"])
        } else if output.status.success() {
            return Ok(Ok(value));
        } else {
            (&value["code"], &value["message"])
        };
        let string = |value: &Value| value.as_str().unwrap_or("unknown").to_owned();
        Ok(Err(Refusal {
            code: string(refusal.0),
            message: string(refusal.1),
        }))
    }

    fn execute(&self, arguments: &[&str]) -> Result<Output> {
        Command::new(&self.executable)
            .args(arguments)
            .output()
            .with_context(|| format!("cannot run {}", self.executable.display()))
    }

    fn is_serving(&self) -> Result<bool> {
        Ok(self.execute(&["status"])?.status.success())
    }

    fn serve(&self) -> Result<()> {
        let mut command = Command::new(&self.executable);
        command
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        platform::detach(&mut command)
            .spawn()
            .context("cannot start cua-driver")?;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(200));
            if self.is_serving()? {
                return Ok(());
            }
        }
        bail!("cua-driver did not start; run `cua-driver permissions grant`")
    }
}

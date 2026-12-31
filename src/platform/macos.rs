use std::ffi::OsStr;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use objc2::{AnyThread, rc::Retained};
use objc2_app_kit::NSRunningApplication;
use objc2_foundation::{NSArray, NSBundle, NSData, NSDictionary, NSLocale, NSString, ns_string};
use objc2_vision::{VNImageRequestHandler, VNRecognizeTextRequest, VNRequestTextRecognitionLevel};

use super::App;
use crate::store;

pub fn running() -> Option<App> {
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(ns_string!(
        "com.openai.sky.dive"
    ));
    let app = apps.iter().find(|app| !app.isTerminated())?;
    let url = app.bundleURL()?;
    let version = NSBundle::bundleWithURL(&url)
        .and_then(|bundle| {
            bundle.objectForInfoDictionaryKey(ns_string!("CFBundleShortVersionString"))
        })
        .and_then(|version| version.downcast::<NSString>().ok())
        .map(|version| version.to_string());
    Some(App {
        pid: app.processIdentifier(),
        path: PathBuf::from(url.path()?.to_string()),
        version,
    })
}

/// Skydive gets its account from the ChatGPT app, so a cold start goes through ChatGPT's deep
/// link. ChatGPT comes to the front when it handles the link.
pub fn launch() -> Result<()> {
    open(OsStr::new("codex://skydive")).context("cannot start Skydive through the ChatGPT app")
}

pub fn reopen(app: &App) -> Result<()> {
    open(app.path.as_os_str())
}

fn open(target: &OsStr) -> Result<()> {
    let output = Command::new("/usr/bin/open")
        .arg("-g")
        .arg(target)
        .output()?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// Skydive opens in the input mode it used last, so voice would turn the microphone on again.
pub fn reset_input_mode() -> Result<()> {
    let output = Command::new("/usr/bin/defaults")
        .args(["write", "com.openai.sky.dive", "skydive.launcherInput"])
        .args(["-string", "text"])
        .output()?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

pub fn open_store(app: &App) -> Result<Option<PathBuf>> {
    // -nP skips host and port lookups. The exit status also reports unrelated unreadable files.
    let output = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-Fn", "-a", "-p", &app.pid.to_string()])
        .output()?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .map(PathBuf::from)
        .find(|path| path.file_name() == Some(OsStr::new(store::FILE_NAME))))
}

pub fn task_root() -> Result<PathBuf> {
    Ok(library()?.join("Application Support/com.openai.sky.dive/Tasks"))
}

pub fn detach(command: &mut Command) -> &mut Command {
    command.process_group(0)
}

/// Vision keeps its compiled models here too; without them the next recognition takes a minute.
pub fn cache_dir() -> Result<PathBuf> {
    Ok(library()?.join("Caches/sdctl"))
}

fn library() -> Result<PathBuf> {
    Ok(std::env::home_dir()
        .context("no home directory")?
        .join("Library"))
}

pub fn recognize_line(png: &[u8]) -> Result<String> {
    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    request.setUsesLanguageCorrection(true);
    let languages = recognition_languages(&request)?;
    request.setRecognitionLanguages(&languages);

    let handler = VNImageRequestHandler::initWithData_options(
        VNImageRequestHandler::alloc(),
        &NSData::with_bytes(png),
        &NSDictionary::new(),
    );
    handler
        .performRequests_error(&NSArray::from_slice(&[&***request]))
        .map_err(|error| anyhow::anyhow!("text recognition failed: {error}"))?;

    let mut parts: Vec<(f64, String)> = request
        .results()
        .iter()
        .flat_map(|observations| observations.iter())
        .filter_map(|observation| {
            let text = observation
                .topCandidates(1)
                .firstObject()?
                .string()
                .to_string();
            Some((unsafe { observation.boundingBox() }.origin.x, text))
        })
        .collect();
    parts.sort_by(|(a, _), (b, _)| a.total_cmp(b));
    Ok(parts
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join(" "))
}

fn recognition_languages(request: &VNRecognizeTextRequest) -> Result<Retained<NSArray<NSString>>> {
    let supported = unsafe { request.supportedRecognitionLanguagesAndReturnError() }
        .map_err(|error| anyhow::anyhow!("cannot list recognition languages: {error}"))?;
    let supported: Vec<String> = supported
        .iter()
        .map(|language| language.to_string())
        .collect();
    let mut languages: Vec<&str> = Vec::new();
    for preferred in NSLocale::preferredLanguages()
        .iter()
        .map(|language| language.to_string())
    {
        let code = |tag: &str| tag.split('-').next().map(str::to_owned);
        let matching = supported
            .iter()
            .find(|language| **language == preferred)
            .or_else(|| {
                supported
                    .iter()
                    .find(|language| code(language) == code(&preferred))
            });
        if let Some(language) = matching.filter(|language| !languages.contains(&language.as_str()))
        {
            languages.push(language);
        }
    }
    if !languages.contains(&"en-US") {
        languages.push("en-US");
    }
    let languages: Vec<_> = languages.into_iter().map(NSString::from_str).collect();
    Ok(NSArray::from_retained_slice(&languages))
}

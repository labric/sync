use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

// CI also bounds the step if a host capture or OCR command hangs.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const CAPTURE_INTERVAL: Duration = Duration::from_secs(1);

fn main() -> Result<(), String> {
    let mut args = env::args_os().skip(1);
    let Some(executable) = args
        .next()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && args.next().is_none())
    else {
        return Err("usage: packaged_pairing <absolute path to packaged app executable>".into());
    };
    let temp = env::var_os("RUNNER_TEMP").ok_or("RUNNER_TEMP is required on the CI desktop")?;
    let image =
        Screenshot(PathBuf::from(temp).join(format!("sync-pairing-{}.png", std::process::id())));

    let (prompt, refresh) = image.read()?;
    if prompt.is_some() || refresh {
        return Err(
            "pairing text was already visible before launch; use a clean CI desktop".into(),
        );
    }

    let mut app = App(Command::new(executable)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("launch packaged app: {error}"))?);
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        app.check_running()?;
        let (prompt, refresh) = image.read()?;
        app.check_running()?;
        if Instant::now() >= deadline {
            break;
        }
        if let (Some(prompt), true) = (prompt, refresh) {
            println!("Packaged app rendered pairing controls: '{prompt}' and 'Refresh pair code'");
            return Ok(());
        }
        thread::sleep(CAPTURE_INTERVAL);
    }
    Err(
        "timed out waiting for the pairing instructions and Refresh pair code in one screenshot"
            .into(),
    )
}

struct App(Child);

impl App {
    fn check_running(&mut self) -> Result<(), String> {
        match self.0.try_wait() {
            Ok(None) => Ok(()),
            Ok(Some(status)) => Err(format!(
                "packaged app exited before the pairing check ({status})"
            )),
            Err(error) => Err(format!("poll packaged app: {error}")),
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Screenshot(PathBuf);

impl Screenshot {
    fn read(&self) -> Result<(Option<&'static str>, bool), String> {
        match fs::remove_file(&self.0) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(format!("remove previous screenshot: {error}")),
        }
        let mut capture = screen_capture(&self.0);
        let tool = capture.get_program().to_string_lossy().into_owned();
        let status = capture
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| format!("start desktop capture with {tool}: {error}"))?;
        if !status.success() {
            return Err(format!("desktop capture failed with {tool} ({status})"));
        }
        let ocr = Command::new("tesseract")
            .arg(&self.0)
            .args(["stdout", "-l", "eng", "--psm", "11"])
            .output()
            .map_err(|error| format!("start Tesseract OCR: {error}"))?;
        if !ocr.status.success() {
            return Err(format!("Tesseract OCR failed ({})", ocr.status));
        }

        // OCR may insert spaces or drop URL punctuation.
        let text: String = String::from_utf8_lossy(&ocr.stdout)
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|character| character.to_ascii_lowercase())
            .collect();
        let prompt = match (
            text.contains("enterthiscodeat"),
            text.contains("labriccopair"),
        ) {
            (true, true) => Some("Enter this code at labric.co/pair"),
            (true, false) => Some("Enter this code at"),
            (false, true) => Some("labric.co/pair"),
            (false, false) => None,
        };
        Ok((prompt, text.contains("refreshpaircode")))
    }
}

impl Drop for Screenshot {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(target_os = "macos")]
fn screen_capture(path: &Path) -> Command {
    let mut command = Command::new("/usr/sbin/screencapture");
    command.args(["-x", "-t", "png"]).arg(path);
    command
}

#[cfg(target_os = "linux")]
fn screen_capture(path: &Path) -> Command {
    let mut command = Command::new("scrot");
    command.arg(path);
    command
}

#[cfg(target_os = "windows")]
fn screen_capture(path: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    // Hide the console so it cannot cover the app window.
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let mut command = Command::new("powershell.exe");
    command
        .creation_flags(CREATE_NO_WINDOW)
        .env("SYNC_PAIRING_CAPTURE_PATH", path)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"
            $ErrorActionPreference = 'Stop'
            Add-Type -AssemblyName System.Drawing, System.Windows.Forms
            $screen = [Windows.Forms.SystemInformation]::VirtualScreen
            $bitmap = [Drawing.Bitmap]::new($screen.Width, $screen.Height)
            $graphics = [Drawing.Graphics]::FromImage($bitmap)
            try {
                $graphics.CopyFromScreen($screen.Location, [Drawing.Point]::Empty, $screen.Size)
                $bitmap.Save($env:SYNC_PAIRING_CAPTURE_PATH, [Drawing.Imaging.ImageFormat]::Png)
            } finally {
                $graphics.Dispose()
                $bitmap.Dispose()
            }
        "#,
        ]);
    command
}

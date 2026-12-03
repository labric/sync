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

    let baseline = image.read()?;
    fs::remove_file(&image.0).map_err(|error| format!("remove prelaunch screenshot: {error}"))?;
    if baseline.prompt().is_some() || baseline.refresh {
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
    let mut last = None;
    while Instant::now() < deadline {
        app.check_running()?;
        let labels = image.read()?;
        app.check_running()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let (Some(prompt), true, false) = (labels.prompt(), labels.refresh, remaining.is_zero())
        {
            println!("Packaged app rendered pairing controls: '{prompt}' and 'Refresh pair code'");
            return Ok(());
        }
        last = Some(labels);
        thread::sleep(CAPTURE_INTERVAL.min(remaining));
    }
    app.check_running()?;
    let last = last.ok_or("timed out before capturing the packaged app desktop")?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if env::var_os("GITHUB_ACTIONS").is_some_and(|value| value == "true") {
        // These CI jobs use fresh, unpaired desktops with real pairing disabled.
        if let Err(error) = fs::rename(&image.0, image.0.with_file_name("sync-pairing-timeout.png"))
        {
            eprintln!("Could not preserve timeout screenshot ({error})");
        }
    }
    Err(format!(
        "timed out waiting for the pairing screen (last screenshot: 'Enter this code at'={}, 'labric.co/pair'={}, 'Refresh pair code'={})",
        last.instructions, last.address, last.refresh
    ))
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

struct Labels {
    instructions: bool,
    address: bool,
    refresh: bool,
}

impl Labels {
    fn prompt(&self) -> Option<&'static str> {
        match (self.instructions, self.address) {
            (true, true) => Some("Enter this code at labric.co/pair"),
            (true, false) => Some("Enter this code at"),
            (false, true) => Some("labric.co/pair"),
            (false, false) => None,
        }
    }
}

impl Screenshot {
    fn read(&self) -> Result<Labels, String> {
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
        let labels = self.labels(&[])?;
        #[cfg(target_os = "macos")]
        if labels.prompt().is_none() || !labels.refresh {
            return self.read_low_contrast(labels);
        }
        Ok(labels)
    }

    #[cfg(target_os = "macos")]
    fn read_low_contrast(&self, labels: Labels) -> Result<Labels, String> {
        // Upscale small gray text before applying Tesseract's adaptive Otsu threshold.
        let adjusted = Screenshot(self.0.with_extension("ocr.png"));
        let conversion = Command::new("magick")
            .arg(&self.0)
            .args(["-colorspace", "gray", "-resize", "200%"])
            .arg(&adjusted.0)
            .output()
            .map_err(|error| format!("start ImageMagick: {error}"))?;
        if !conversion.status.success() {
            return Err(format!("ImageMagick failed ({})", conversion.status));
        }
        let enhanced = adjusted.labels(&["-c", "thresholding_method=1"])?;
        Ok(Labels {
            instructions: labels.instructions || enhanced.instructions,
            address: labels.address || enhanced.address,
            refresh: labels.refresh || enhanced.refresh,
        })
    }

    fn labels(&self, options: &[&str]) -> Result<Labels, String> {
        let ocr = Command::new("tesseract")
            .arg(&self.0)
            .args(["stdout", "-l", "eng", "--psm", "11"])
            .args(options)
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
        Ok(Labels {
            instructions: text.contains("enterthiscodeat"),
            address: text.contains("labriccopair"),
            refresh: text.contains("refreshpaircode"),
        })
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

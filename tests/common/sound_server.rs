//! A sound server of its own for a test: PulseAudio, or PipeWire when `SYNCLY_TEST_SERVER=pipewire`.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Stopped when it is dropped, with everything it started.
pub struct Server {
    process: Child,
    pub dir: PathBuf,
}

impl Server {
    /// `name` keeps those apart that run at the same time.
    #[allow(dead_code, reason = "not every test needs it")]
    pub fn start(name: &str) -> Self {
        Self::start_with(name, false)
    }

    /// `remembers`: like a real one, it gives outputs the volume back that they had when they were last there.
    /// PipeWire always does.
    pub fn start_with(name: &str, remembers: bool) -> Self {
        use std::os::unix::process::CommandExt;
        let pipewire = std::env::var("SYNCLY_TEST_SERVER").is_ok_and(|s| s == "pipewire");
        let dir = std::env::temp_dir().join(format!("syncly-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("pulse")).unwrap();
        let socket = dir.join("pulse/native");
        // Safety: nothing else runs in this process yet.
        unsafe {
            std::env::set_var("PULSE_SERVER", format!("unix:{}", socket.display()));
            std::env::set_var("PULSE_RUNTIME_PATH", dir.join("pulse"));
            // The Bluetooth of whoever runs this is not to be touched.
            std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}", dir.join("no-bus").display()));
        }
        let mut command = if pipewire {
            let mut c = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/pipewire.sh"));
            c.arg(&dir);
            c
        } else {
            let mut c = Command::new("pulseaudio");
            c.args(["-n", "--daemonize=no", "--use-pid-file=no", "--exit-idle-time=-1", "--log-level=error", "-L"]);
            c.arg(format!("module-native-protocol-unix auth-anonymous=1 socket={}", socket.display()));
            if remembers {
                // In its own folder, and not with the volumes of whoever runs this.
                c.args(["-L", "module-device-restore"]).env("PULSE_STATE_PATH", dir.join("state"));
            }
            c
        };
        // In its own group, so everything it starts can be stopped together.
        let process = command.process_group(0).stderr(Stdio::null()).spawn().expect("a sound server is installed");
        wait_for("the sound server", 10.0, || socket.exists() && pactl(&["info"]).is_some());
        // PipeWire answers a little before its session manager is ready to change defaults.
        std::thread::sleep(Duration::from_secs(if pipewire { 2 } else { 0 }));
        Self { process, dir }
    }
}

impl Server {
    /// Sends a signal to a program that was started with it. Returns whether there is one.
    #[allow(dead_code, reason = "not every test needs it")]
    pub fn signal(&self, signal: &str, program: &str) -> bool {
        let group = self.process.id().to_string();
        Command::new("pkill").args([signal, "-g", &group, "-x", program]).status().unwrap().success()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let group = format!("-{}", self.process.id());
        let _ = Command::new("kill").args(["--", &group]).status();
        // A test may have frozen it, and then it would never hear of that.
        let _ = Command::new("kill").args(["-CONT", "--", &group]).stderr(Stdio::null()).status();
        let _ = self.process.wait();
        // What it started takes a moment longer to end, and may still write something there.
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.dir).is_ok() || !self.dir.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

pub fn pactl(args: &[&str]) -> Option<String> {
    let out = Command::new("pactl").args(args).stderr(Stdio::null()).output().unwrap();
    out.status.success().then(|| String::from_utf8(out.stdout).unwrap().trim().to_owned())
}

pub fn add_sink(name: &str, label: &str, rate: u32) {
    let ok = pactl(&[
        "load-module",
        "module-null-sink",
        &format!("sink_name={name}"),
        &format!("rate={rate}"),
        // Without this they deliver sound in lumps of up to two seconds, unlike any real speaker.
        "norewinds=1",
        &format!("sink_properties='device.description=\"{label}\"'"),
    ]);
    assert!(ok.is_some(), "could not add {name}");
}

pub fn wait_for(what: &str, seconds: f64, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed().as_secs_f64() < seconds, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

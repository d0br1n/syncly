//! Runs the extra places for speakers against a pretend BlueZ on a private bus. The pretend BlueZ does
//! what versions before 5.83 do: a speaker that finds no free endpoint stays connected without sound.
//!
//! Needs `dbus-daemon`, which every Linux desktop has.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use syncly::audio::sbc::{BANDS, FRAME, Format, share_out, window};
use syncly::audio::slots::{self, Slots};
use syncly::audio::{self, Volume};
use syncly::clock::now;
use zbus::blocking::connection::Builder;
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value};

#[path = "common/sbc_decoder.rs"]
mod decoder;

const ADAPTER: &str = "/org/bluez/hci0";
const AUDIO_SINK: &str = "0000110b-0000-1000-8000-00805f9b34fb";
const JBL: &str = "AA_AA_AA_AA_AA_03";

struct Bus {
    process: Child,
    dir: PathBuf,
}

impl Bus {
    fn start() -> Self {
        let dir = std::env::temp_dir().join(format!("syncly-bus-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let address = format!("unix:path={}", dir.join("bus").display());
        // Safety: nothing else runs in this process yet.
        unsafe { std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", &address) };
        let arguments = ["--session", "--nofork", "--nopidfile", "--address", &address];
        let process = Command::new("dbus-daemon").args(arguments).spawn().expect("dbus-daemon is installed");
        wait_for("the bus", 5.0, || dir.join("bus").exists());
        Self { process, dir }
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn wait_for(what: &str, seconds: f64, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed().as_secs_f64() < seconds, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the pretend BlueZ remembers.
#[derive(Default)]
struct State {
    /// Owner and path of every endpoint on offer.
    endpoints: Vec<(String, OwnedObjectPath)>,
    /// The far end of the connection to the speaker that is playing.
    air: Option<UnixStream>,
    attempts: usize,
    /// A speaker is playing, or has been told to stop and has not answered yet.
    busy: bool,
    /// The real one dies when an endpoint is withdrawn meanwhile (seen with 5.72).
    crashed: bool,
    /// The speaker has stopped by itself.
    silenced: bool,
}

type Shared = Arc<Mutex<State>>;

struct Adapter;

#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    #[zbus(property)]
    fn powered(&self) -> bool {
        true
    }
}

struct Media(Shared);

#[zbus::interface(name = "org.bluez.Media1")]
impl Media {
    fn register_endpoint(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        endpoint: OwnedObjectPath,
        properties: HashMap<String, OwnedValue>,
    ) {
        assert_eq!(properties["Codec"].downcast_ref::<u8>().unwrap(), 0);
        self.0.lock().unwrap().endpoints.push((header.sender().unwrap().to_string(), endpoint));
    }

    fn unregister_endpoint(&self, endpoint: OwnedObjectPath) {
        let mut state = self.0.lock().unwrap();
        state.crashed |= state.busy;
        state.endpoints.retain(|(_, e)| *e != endpoint);
    }
}

struct Device {
    address: String,
    name: String,
    state: Shared,
}

#[zbus::interface(name = "org.bluez.Device1")]
impl Device {
    #[zbus(property)]
    fn address(&self) -> String {
        self.address.replace('_', ":")
    }

    #[zbus(property)]
    fn alias(&self) -> String {
        self.name.clone()
    }

    #[zbus(property)]
    fn connected(&self) -> bool {
        true
    }

    #[zbus(property, name = "UUIDs")]
    fn uuids(&self) -> Vec<String> {
        vec!["0000111e-0000-1000-8000-00805f9b34fb".into(), AUDIO_SINK.into()]
    }

    async fn connect_profile(&self, role: String, #[zbus(connection)] bus: &zbus::Connection) -> zbus::fdo::Result<()> {
        assert_eq!(role, AUDIO_SINK);
        let endpoint = {
            let mut state = self.state.lock().unwrap();
            state.attempts += 1;
            state.endpoints.first().cloned()
        };
        let (owner, path) = endpoint.ok_or(zbus::fdo::Error::Failed("Unable to select SEP".into()))?;
        let endpoint = Some("org.bluez.MediaEndpoint1");
        let offered = vec![0xFFu8, 0xFF, 2, 53];
        let answer = bus.call_method(Some(&*owner), &path, endpoint, "SelectConfiguration", &offered).await?;
        let agreed: Vec<u8> = answer.body().deserialize()?;
        let device = ObjectPath::try_from(device_path(&self.address)).unwrap();
        let transport = transport_path(&self.address);
        let made = Transport { device: device.clone().into(), volume: 127, state: self.state.clone() };
        bus.object_server().at(&*transport, made).await?;
        let properties: HashMap<&str, Value> =
            HashMap::from([("Device", device.into()), ("Configuration", agreed.into())]);
        let transport = ObjectPath::try_from(transport).unwrap();
        bus.call_method(Some(&*owner), &path, endpoint, "SetConfiguration", &(transport, properties)).await?;
        Ok(())
    }
}

struct Transport {
    device: OwnedObjectPath,
    volume: u16,
    state: Shared,
}

#[zbus::interface(name = "org.bluez.MediaTransport1")]
impl Transport {
    #[zbus(property)]
    fn device(&self) -> OwnedObjectPath {
        self.device.clone()
    }

    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        "0000110a-0000-1000-8000-00805f9b34fb".into()
    }

    #[zbus(property)]
    fn state(&self) -> String {
        let state = self.state.lock().unwrap();
        if state.busy && !state.silenced { "active".into() } else { "idle".into() }
    }

    #[zbus(property)]
    fn volume(&self) -> u16 {
        self.volume
    }

    #[zbus(property)]
    fn set_volume(&mut self, volume: u16) {
        self.volume = volume;
    }

    fn acquire(&self) -> (OwnedFd, u16, u16) {
        let (near, far) = UnixStream::pair().unwrap();
        let mut state = self.state.lock().unwrap();
        state.air = Some(far);
        state.busy = true;
        (std::os::fd::OwnedFd::from(near).into(), 672, 672)
    }

    fn release(&self) {
        // The speaker takes a moment to answer.
        std::thread::sleep(Duration::from_millis(200));
        self.state.lock().unwrap().busy = false;
    }
}

fn device_path(address: &str) -> String {
    format!("{ADAPTER}/dev_{address}")
}

fn transport_path(address: &str) -> String {
    format!("{ADAPTER}/dev_{address}/sep1/fd0")
}

/// Reads whole packets of the size the first one has, and returns each with the time it arrived.
fn receive(mut air: UnixStream, seconds: f64) -> Vec<(f64, Vec<u8>)> {
    let format = Format { rate: 48_000, bitpool: 40 };
    let size = 13 + (672 - 13) / format.frame_bytes() * format.frame_bytes();
    air.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let until = now() + seconds;
    let mut packets = vec![];
    while now() < until {
        let mut packet = vec![0; size];
        air.read_exact(&mut packet).expect("sound keeps coming");
        packets.push((now(), packet));
    }
    packets
}

#[test]
fn a_refused_speaker_gets_a_place_and_plays() {
    env_logger::init();
    let bus = Bus::start();
    let state = Shared::default();
    let address = std::env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap();
    let device = |n: usize, name: &str| Device {
        address: format!("AA_AA_AA_AA_AA_0{n}"),
        name: name.into(),
        state: state.clone(),
    };
    let served = |n: usize| {
        let device = ObjectPath::try_from(device_path(&format!("AA_AA_AA_AA_AA_0{n}"))).unwrap().into();
        Transport { device, volume: 60, state: state.clone() }
    };
    let bluez = Builder::address(&*address)
        .unwrap()
        .serve_at("/", zbus::fdo::ObjectManager)
        .unwrap()
        .serve_at(ADAPTER, Adapter)
        .unwrap()
        .serve_at(ADAPTER, Media(state.clone()))
        .unwrap()
        // Two that the sound server plays to, and one it had no room for.
        .serve_at(device_path("AA_AA_AA_AA_AA_01"), device(1, "Bose"))
        .unwrap()
        .serve_at(transport_path("AA_AA_AA_AA_AA_01"), served(1))
        .unwrap()
        .serve_at(device_path("AA_AA_AA_AA_AA_02"), device(2, "Sony"))
        .unwrap()
        .serve_at(transport_path("AA_AA_AA_AA_AA_02"), served(2))
        .unwrap()
        .serve_at(device_path(JBL), device(3, "JBL Charge"))
        .unwrap()
        .name("org.bluez")
        .unwrap()
        .build()
        .unwrap();

    let mut slots = Slots::on(zbus::blocking::Connection::system().unwrap(), Duration::from_millis(300));
    assert_eq!(slots.scan().unwrap(), vec![], "nobody has a place yet");
    assert_eq!(state.lock().unwrap().endpoints.len(), 4);
    slots.scan().unwrap();
    assert_eq!(state.lock().unwrap().attempts, 0, "the sound server gets time to connect it");
    // BlueZ may ask for a speaker that sat here last time, although the sound server has room for it.
    let (owner, endpoint) = state.lock().unwrap().endpoints[0].clone();
    let interface = Some("org.bluez.MediaEndpoint1");
    let offered = vec![0xFFu8, 0xFF, 2, 53];
    assert!(bluez.call_method(Some(&*owner), &endpoint, interface, "SelectConfiguration", &offered).is_err());
    std::thread::sleep(Duration::from_millis(350));
    let mut found = vec![];
    wait_for("the refused speaker to get a place", 3.0, || {
        found = slots.scan().unwrap();
        !found.is_empty()
    });
    assert_eq!(state.lock().unwrap().attempts, 1);
    let volume = |level| Some(Volume { level, muted: false, balance: vec![] });
    assert_eq!(found, vec![slots::Speaker { address: JBL.into(), name: "JBL Charge".into(), volume: volume(1.0) }]);
    assert!(slots::has(JBL) && !slots::has("AA_AA_AA_AA_AA_01"));

    slots::set_volume(JBL, 0.5).unwrap();
    assert_eq!(slots.scan().unwrap()[0].volume, volume(64.0 / 127.0));

    // A click that is due at a known moment.
    let click = Arc::new(Mutex::new(f64::INFINITY));
    let failed = Arc::new(AtomicBool::new(false));
    let due = click.clone();
    let start = move |rate: f64| {
        assert_eq!(rate, 48_000.0);
        Box::new(move |block: &mut [f32], heard_at: f64| {
            let at = (*due.lock().unwrap() - heard_at) * rate;
            if (0.0..(block.len() / 2) as f64).contains(&at) {
                block[at as usize * 2] = 0.9;
            }
        }) as audio::Render
    };
    let stream = audio::play(&format!("bluez_output.{JBL}.1"), start, failed.clone()).unwrap();
    wait_for("the speaker to be opened", 3.0, || state.lock().unwrap().air.is_some());
    let air = state.lock().unwrap().air.as_ref().unwrap().try_clone().unwrap();
    let click_at = now() + 1.0;
    *click.lock().unwrap() = click_at;
    let packets = receive(air, 2.0);

    let samples_each = 7 * FRAME;
    let (mut sound, mut decoder) = (vec![], decoder::Decoder::new());
    for (n, (_, packet)) in packets.iter().enumerate() {
        assert_eq!(packet[..2], [0x80, 0x60]);
        assert_eq!(u16::from_be_bytes([packet[2], packet[3]]) as usize, n, "no packet is missing");
        assert_eq!(u32::from_be_bytes(packet[4..8].try_into().unwrap()) as usize, n * samples_each);
        assert_eq!(packet[12], 7);
        let mut rest = &packet[13..];
        while !rest.is_empty() {
            rest = &rest[decoder.decode(rest, &mut sound)..];
        }
    }
    let peak = |c: usize| (0..sound.len()).max_by(|a, b| sound[*a][c].abs().total_cmp(&sound[*b][c].abs())).unwrap();
    assert!(sound[peak(0)][0].abs() > 0.3 && sound[peak(1)][1].abs() < 0.05, "left only");
    // Sound is handed over 50 ms before it is due, and the format's filters delay it by 73 samples.
    let handed_over = packets[(peak(0) - 73) / samples_each].0;
    let early = click_at - handed_over;
    println!("the click was handed over {:.1} ms early", early * 1000.0);
    assert!((0.0..0.08).contains(&early), "{early} s early");
    let pace = (packets.len() - 1) as f64 * samples_each as f64 / 48_000.0 / (packets.last().unwrap().0 - packets[0].0);
    assert!((pace - 1.0).abs() < 0.03, "sound arrives at {pace} times the right speed");
    assert!(!failed.load(Ordering::Relaxed));

    // Closing everything while it plays. The speaker has to stop before its place is withdrawn.
    drop(slots);
    assert!(!state.lock().unwrap().crashed, "a real Bluetooth service would have crashed");
    assert!(state.lock().unwrap().endpoints.is_empty(), "all places are withdrawn");
    wait_for("the stream to end", 4.0, || failed.load(Ordering::Relaxed));
    drop(stream);
    assert!(!slots::has(JBL));

    // And again from the start.
    bluez.object_server().remove::<Transport, _>(transport_path(JBL)).unwrap();
    let mut slots = Slots::on(zbus::blocking::Connection::system().unwrap(), Duration::from_millis(300));
    wait_for("the speaker to get a place again", 5.0, || !slots.scan().unwrap().is_empty());
    let failed = Arc::new(AtomicBool::new(false));
    let silence = |_| Box::new(|_: &mut [f32], _| {}) as audio::Render;
    let stream = audio::play(&format!("bluez_output.{JBL}.1"), silence, failed.clone()).unwrap();
    wait_for("the speaker to be opened again", 3.0, || state.lock().unwrap().busy);

    // A phone takes the speaker over. The connection still accepts sound, but nobody hears it.
    std::thread::sleep(Duration::from_millis(2100));
    slots.scan().unwrap();
    assert!(!failed.load(Ordering::Relaxed));
    state.lock().unwrap().silenced = true;
    slots.scan().unwrap();
    wait_for("the silence to be noticed", 4.0, || failed.load(Ordering::Relaxed));
    drop(stream);
    state.lock().unwrap().silenced = false;
    let failed = Arc::new(AtomicBool::new(false));
    let silence = |_| Box::new(|_: &mut [f32], _| {}) as audio::Render;
    let stream = audio::play(&format!("bluez_output.{JBL}.1"), silence, failed.clone()).unwrap();
    wait_for("the speaker to be opened once more", 3.0, || state.lock().unwrap().busy);

    // The speaker is switched off.
    let (owner, endpoint) = state.lock().unwrap().endpoints[0].clone();
    let transport = ObjectPath::try_from(transport_path(JBL)).unwrap();
    let name = Some("org.bluez.MediaEndpoint1");
    bluez.call_method(Some(&*owner), &endpoint, name, "ClearConfiguration", &transport).unwrap();
    bluez.object_server().remove::<Transport, _>(&transport).unwrap();
    bluez.object_server().remove::<Device, _>(device_path(JBL)).unwrap();
    state.lock().unwrap().air = None;
    wait_for("the stream to fail", 4.0, || failed.load(Ordering::Relaxed));
    assert_eq!(slots.scan().unwrap(), vec![]);
    assert!(!slots::has(JBL));
    drop(stream);

    // Turning the setting off takes the places back.
    drop(slots);
    wait_for("the places to be withdrawn", 2.0, || state.lock().unwrap().endpoints.is_empty());
    drop(bluez);
    drop(bus);
}

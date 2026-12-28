//! Extra places for Bluetooth speakers on Linux.
//!
//! Before version 5.83, BlueZ lets each audio endpoint serve one speaker at a time, and the sound server
//! offers only two that every speaker can use. A third speaker connects but is refused sound, and never
//! becomes an output. BlueZ does try the endpoints of other programs too, once the sound server's own
//! are taken. So Syncly offers some, and plays directly to the speakers that end up there.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{ErrorKind, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use zbus::blocking::Connection;
use zbus::zvariant::{self, ObjectPath, OwnedObjectPath, OwnedValue, Value};

use super::sbc::{Encoder, FRAME, Format};
use super::{Render, Volume};
use crate::clock::now;

const BLUEZ: &str = "org.bluez";
const TRANSPORT: &str = "org.bluez.MediaTransport1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// The roles of the computer and of a speaker.
const AUDIO_SOURCE: &str = "0000110a-0000-1000-8000-00805f9b34fb";
const AUDIO_SINK: &str = "0000110b-0000-1000-8000-00805f9b34fb";

const PER_ADAPTER: usize = 4;
/// Good quality at three quarters of the usual radio time, since several speakers share the radio.
const BITPOOL: u8 = 40;
/// 44.1 and 48 kHz stereo, 16 blocks, 8 bands, bits by loudness.
const CAPABILITIES: [u8; 4] = [0x30 | 0x02, 0x10 | 0x04 | 0x01, 2, BITPOOL];
/// The full volume of a Bluetooth speaker.
const FULL_VOLUME: f32 = 127.0;
/// How long a program may take to answer. The engine waits for it.
const TIMEOUT: Duration = Duration::from_secs(5);
/// The sound server gets this long to connect a speaker itself.
const PATIENCE: Duration = Duration::from_secs(8);
const TRIES: u32 = 3;
/// After an adapter turned down the offer, for example because it was just being switched on.
const OFFER_AGAIN_SECONDS: f64 = 30.0;
/// BlueZ takes a moment to say that a speaker is playing.
const STARTING_SECONDS: f64 = 2.0;

/// How far ahead of time sound is handed over, to ride over scheduling hiccups.
const LEAD: f64 = 0.05;
/// After a longer gap, such as the computer sleeping, carry on from now instead of catching up.
const HOPELESS: f64 = 0.5;
/// A packet the radio has no room for within this time is left out. Late sound would push back
/// everything after it.
const CONGESTED_MS: i32 = 40;

/// Every object of BlueZ with its interfaces and their properties.
type Objects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

/// A speaker that was given one of the places.
#[derive(Clone)]
struct Place {
    bus: Connection,
    transport: OwnedObjectPath,
    format: Format,
    feeds: Arc<Feeds>,
}

/// The speakers being played to. BlueZ 5.72 crashes, and with it every Bluetooth connection, when an
/// endpoint is withdrawn while a speaker plays or has not yet confirmed that it stopped.
#[derive(Default)]
struct Feeds {
    running: Mutex<HashMap<OwnedObjectPath, Arc<Feed>>>,
    ended: Condvar,
    closing: AtomicBool,
}

struct Feed {
    /// When the speaker began to accept sound. Later than anything before that.
    began: Mutex<f64>,
    /// The speaker has stopped by itself, for example because a phone plays on it.
    cut: AtomicBool,
}

impl Feeds {
    fn begin(&self, transport: &OwnedObjectPath) -> Result<Arc<Feed>> {
        let mut running = self.running.lock().unwrap();
        ensure!(!self.closing.load(Ordering::Relaxed), "The place was withdrawn");
        ensure!(!running.contains_key(transport), "The speaker is still busy");
        let feed = Arc::new(Feed { began: Mutex::new(f64::INFINITY), cut: AtomicBool::new(false) });
        running.insert(transport.clone(), feed.clone());
        Ok(feed)
    }

    fn end(&self, transport: &OwnedObjectPath) {
        self.running.lock().unwrap().remove(transport);
        self.ended.notify_all();
    }

    /// Stop playing everywhere. Returns whether every speaker has confirmed it.
    fn close(&self) -> bool {
        let running = self.running.lock().unwrap();
        self.closing.store(true, Ordering::Relaxed);
        running.values().for_each(|feed| feed.cut.store(true, Ordering::Relaxed));
        let (running, _) = self.ended.wait_timeout_while(running, TIMEOUT * 2, |r| !r.is_empty()).unwrap();
        running.is_empty()
    }
}

/// By transport: the speaker and the format agreed with it. Kept up to date by BlueZ's calls.
type Given = Arc<Mutex<HashMap<OwnedObjectPath, (OwnedObjectPath, Format)>>>;

/// By address, for playing.
static PLACES: Mutex<BTreeMap<String, Place>> = Mutex::new(BTreeMap::new());

#[derive(Clone, Debug, PartialEq)]
pub struct Speaker {
    /// Such as `AA_BB_CC_DD_EE_FF`.
    pub address: String,
    pub name: String,
    /// `None` when the speaker does not let others change it.
    pub volume: Option<Volume>,
}

/// One place, as BlueZ sees it.
struct Endpoint {
    given: Given,
    adapter: OwnedObjectPath,
    offered: Offered,
    invited: Arc<AtomicUsize>,
}

/// Adapters that have been offered places, and when to try again if they turned it down.
type Offered = Arc<Mutex<HashMap<OwnedObjectPath, f64>>>;

#[zbus::interface(name = "org.bluez.MediaEndpoint1")]
impl Endpoint {
    fn select_configuration(&self, offered: Vec<u8>) -> zbus::fdo::Result<Vec<u8>> {
        // BlueZ first tries the endpoint a speaker used last. One that was third yesterday may be the only
        // one today, and then belongs to the sound server.
        if self.invited.load(Ordering::Relaxed) == 0 {
            return Err(zbus::fdo::Error::Failed("only for speakers that found no other place".into()));
        }
        choose(&offered).ok_or_else(|| zbus::fdo::Error::InvalidArgs("no common format".into()))
    }

    fn set_configuration(
        &self,
        transport: OwnedObjectPath,
        properties: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        let agreed = properties.get("Configuration").and_then(bytes).and_then(|c| format(&c));
        let device = properties.get("Device").and_then(path);
        let (Some(format), Some(device)) = (agreed, device) else {
            // Chosen by the speaker. It will be asked again with a format that Syncly can send.
            return Err(zbus::fdo::Error::InvalidArgs("unknown format".into()));
        };
        log::info!("{device} was given an extra place, {format:?}");
        self.given.lock().unwrap().insert(transport, (device, format));
        Ok(())
    }

    fn clear_configuration(&self, transport: OwnedObjectPath) {
        self.given.lock().unwrap().remove(&transport);
    }

    /// BlueZ has dropped the endpoint, because the adapter went away.
    fn release(&self) {
        self.offered.lock().unwrap().remove(&self.adapter);
    }
}

/// The best format both sides know.
fn choose(offered: &[u8]) -> Option<Vec<u8>> {
    let &[modes, structure, lowest, highest] = offered else { return None };
    let rate = [0x10, 0x20].into_iter().find(|rate| modes & rate != 0)?;
    let fits = modes & 0x02 != 0 && structure & 0x15 == 0x15 && lowest <= BITPOOL;
    fits.then(|| vec![rate | 0x02, 0x15, lowest.max(2), highest.min(BITPOOL)])
}

fn format(agreed: &[u8]) -> Option<Format> {
    let &[modes, 0x15, _, bitpool] = agreed else { return None };
    let rate = match modes {
        0x12 => 48_000,
        0x22 => 44_100,
        _ => return None,
    };
    Some(Format { rate, bitpool })
}

fn bytes(value: &OwnedValue) -> Option<Vec<u8>> {
    Vec::try_from(value.try_clone().ok()?).ok()
}

fn path(value: &OwnedValue) -> Option<OwnedObjectPath> {
    Some(value.downcast_ref::<ObjectPath>().ok()?.to_owned().into())
}

fn text(value: &OwnedValue) -> Option<String> {
    value.downcast_ref::<&str>().ok().map(str::to_owned)
}

/// A speaker that is connected but has no sound.
struct Refused {
    since: Instant,
    tries: u32,
}

pub struct Slots {
    bus: Connection,
    given: Given,
    /// Which running BlueZ has been offered places, and on which adapters.
    bluez: String,
    offered: Offered,
    /// How many speakers are being helped into a place right now.
    invited: Arc<AtomicUsize>,
    feeds: Arc<Feeds>,
    refused: HashMap<OwnedObjectPath, Refused>,
    patience: Duration,
}

impl Slots {
    pub fn open() -> Result<Self> {
        let bus = zbus::blocking::connection::Builder::system()?.method_timeout(TIMEOUT).build()?;
        Ok(Self::on(bus, PATIENCE))
    }

    pub fn on(bus: Connection, patience: Duration) -> Self {
        Self {
            bus,
            given: Given::default(),
            bluez: String::new(),
            offered: Offered::default(),
            invited: Arc::default(),
            feeds: Arc::default(),
            refused: HashMap::new(),
            patience,
        }
    }

    /// To be called regularly: offers places on new adapters, helps refused speakers into them, and
    /// returns the speakers that have one.
    pub fn scan(&mut self) -> Result<Vec<Speaker>> {
        let names = zbus::blocking::fdo::DBusProxy::new(&self.bus)?;
        // Asking BlueZ itself would start it where somebody has turned it off.
        let owner = names.get_name_owner(BLUEZ.try_into()?).map(|name| name.to_string()).unwrap_or_default();
        if owner != self.bluez {
            self.bluez = owner;
            self.offered.lock().unwrap().clear();
            self.refused.clear();
            self.given.lock().unwrap().clear();
        }
        if self.bluez.is_empty() {
            PLACES.lock().unwrap().clear();
            return Ok(vec![]);
        }
        let call = self.bus.call_method(
            Some(BLUEZ),
            "/",
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        )?;
        let objects: Objects = call.body().deserialize()?;
        self.offer(&objects);
        self.help_refused(&objects);
        self.notice_silenced(&objects);
        Ok(self.speakers(&objects))
    }

    fn offer(&mut self, objects: &Objects) {
        self.offered.lock().unwrap().retain(|adapter, _| objects.contains_key(adapter));
        for (adapter, _) in objects.iter().filter(|(_, interfaces)| interfaces.contains_key("org.bluez.Media1")) {
            if self.offered.lock().unwrap().get(adapter).is_some_and(|again| now() < *again) {
                continue;
            }
            let accepted = endpoints(adapter).try_for_each(|endpoint| self.register(adapter, &endpoint));
            let again = accepted.map_or_else(
                |e| {
                    log::warn!("could not offer extra places for speakers: {e:#}");
                    now() + OFFER_AGAIN_SECONDS
                },
                |()| f64::INFINITY,
            );
            self.offered.lock().unwrap().insert(adapter.clone(), again);
        }
    }

    fn register(&self, adapter: &OwnedObjectPath, endpoint: &str) -> Result<()> {
        let place = Endpoint {
            given: self.given.clone(),
            adapter: adapter.clone(),
            offered: self.offered.clone(),
            invited: self.invited.clone(),
        };
        self.bus.object_server().at(endpoint, place)?;
        let properties: HashMap<&str, Value> = HashMap::from([
            ("UUID", AUDIO_SOURCE.into()),
            ("Codec", 0u8.into()),
            ("Capabilities", CAPABILITIES.to_vec().into()),
            // BlueZ tells speakers that it is supported either way, and then turns down those that use it.
            ("DelayReporting", true.into()),
        ]);
        let endpoint = ObjectPath::try_from(endpoint)?;
        self.bus.call_method(
            Some(BLUEZ),
            adapter,
            Some("org.bluez.Media1"),
            "RegisterEndpoint",
            &(endpoint, properties),
        )?;
        Ok(())
    }

    /// Speakers that connected while there was no place for them do not try again by themselves.
    fn help_refused(&mut self, objects: &Objects) {
        let transports = objects.values().filter_map(|i| i.get(TRANSPORT));
        // Except where the computer is the one that listens, as with a phone.
        let to_device = |t: &&HashMap<String, OwnedValue>| t.get("UUID").and_then(text).is_none_or(|u| u != AUDIO_SINK);
        let served: HashSet<_> = transports.filter(to_device).filter_map(|t| path(t.get("Device")?)).collect();
        let without_sound = |device: &HashMap<String, OwnedValue>| {
            let connected = device.get("Connected").is_some_and(|c| c.downcast_ref::<bool>().unwrap_or(false));
            let roles = device.get("UUIDs").and_then(|u| Vec::<String>::try_from(u.try_clone().ok()?).ok());
            connected && roles.is_some_and(|roles| roles.iter().any(|r| r == AUDIO_SINK))
        };
        let refused: HashSet<_> = objects
            .iter()
            .filter(|(id, i)| !served.contains(*id) && i.get("org.bluez.Device1").is_some_and(without_sound))
            .map(|(id, _)| id.clone())
            .collect();
        self.refused.retain(|id, _| refused.contains(id));
        for id in refused {
            let waiting = self.refused.entry(id.clone()).or_insert(Refused { since: Instant::now(), tries: 0 });
            if waiting.tries < TRIES && waiting.since.elapsed() >= self.patience * (waiting.tries + 1) {
                waiting.tries += 1;
                log::info!("{id} is connected without sound, trying to give it a place");
                // Connecting can take long, and how it went shows in the next scans.
                let (bus, invited) = (self.bus.clone(), self.invited.clone());
                invited.fetch_add(1, Ordering::Relaxed);
                std::thread::spawn(move || {
                    let device = Some("org.bluez.Device1");
                    if let Err(e) = bus.call_method(Some(BLUEZ), &id, device, "ConnectProfile", &AUDIO_SINK) {
                        log::info!("{id} did not take the place: {e}");
                    }
                    invited.fetch_sub(1, Ordering::Relaxed);
                });
            }
        }
    }

    /// A speaker can stop by itself. BlueZ then takes it away from Syncly, but goes on accepting sound that
    /// nobody hears.
    fn notice_silenced(&self, objects: &Objects) {
        for (transport, feed) in self.feeds.running.lock().unwrap().iter() {
            let state = objects.get(transport).and_then(|i| text(i.get(TRANSPORT)?.get("State")?));
            if now() - *feed.began.lock().unwrap() > STARTING_SECONDS && state.is_some_and(|s| s != "active") {
                feed.cut.store(true, Ordering::Relaxed);
            }
        }
    }

    fn speakers(&self, objects: &Objects) -> Vec<Speaker> {
        let mut places = BTreeMap::new();
        let mut speakers = vec![];
        for (transport, (device, format)) in self.given.lock().unwrap().iter() {
            let interface = |id, name| objects.get(id).and_then(|i: &HashMap<String, _>| i.get(name));
            let (Some(device), Some(state)) = (interface(device, "org.bluez.Device1"), interface(transport, TRANSPORT))
            else {
                continue;
            };
            let Some(address) = device.get("Address").and_then(text).map(|a| a.replace(':', "_")) else { continue };
            let volume = state.get("Volume").and_then(|v| v.downcast_ref::<u16>().ok()).map(|v| Volume {
                level: f32::from(v) / FULL_VOLUME,
                muted: false,
                balance: vec![],
            });
            let name = device.get("Alias").and_then(text).unwrap_or_else(|| address.clone());
            let (bus, feeds) = (self.bus.clone(), self.feeds.clone());
            places.insert(address.clone(), Place { bus, transport: transport.clone(), format: *format, feeds });
            speakers.push(Speaker { address, name, volume });
        }
        *PLACES.lock().unwrap() = places;
        speakers
    }
}

fn endpoints(adapter: &OwnedObjectPath) -> impl Iterator<Item = String> {
    let adapter = adapter.rsplit('/').next().unwrap_or_default().to_owned();
    (0..PER_ADAPTER).map(move |i| format!("/app/syncly/{adapter}/place{i}"))
}

impl Drop for Slots {
    /// Takes the places back, which disconnects the sound of the speakers in them.
    fn drop(&mut self) {
        PLACES.lock().unwrap().clear();
        if !self.feeds.close() {
            // Better to leave them to BlueZ, which clears up after programs that end.
            log::warn!("a speaker did not confirm that it stopped");
            return;
        }
        let offered = std::mem::take(&mut *self.offered.lock().unwrap());
        for adapter in offered.keys() {
            for endpoint in endpoints(adapter) {
                let Ok(endpoint) = ObjectPath::try_from(endpoint) else { continue };
                let media = Some("org.bluez.Media1");
                let _ = self.bus.call_method(Some(BLUEZ), adapter, media, "UnregisterEndpoint", &endpoint);
                let _ = self.bus.object_server().remove::<Endpoint, _>(endpoint);
            }
        }
    }
}

fn place(address: &str) -> Option<Place> {
    PLACES.lock().unwrap().get(address).cloned()
}

pub fn has(address: &str) -> bool {
    PLACES.lock().unwrap().contains_key(address)
}

pub fn set_volume(address: &str, level: f32) -> Result<()> {
    let place = place(address).context("The speaker has gone away")?;
    let volume = Value::from((level.clamp(0.0, 1.0) * FULL_VOLUME).round() as u16);
    place.bus.call_method(Some(BLUEZ), &place.transport, Some(PROPERTIES), "Set", &(TRANSPORT, "Volume", volume))?;
    Ok(())
}

/// The sample rate agreed with this speaker.
pub fn rate(address: &str) -> Option<f64> {
    place(address).map(|p| f64::from(p.format.rate))
}

/// Play to a speaker until told to stop. Fails when the speaker goes away.
pub fn feed(address: &str, render: &mut Render, stop: &AtomicBool) -> Result<()> {
    let place = place(address).context("The speaker has gone away")?;
    let feed = place.feeds.begin(&place.transport)?;
    let call = |method| place.bus.call_method(Some(BLUEZ), &place.transport, Some(TRANSPORT), method, &());
    let mut play = || {
        let answer = call("Acquire").context("The speaker did not accept sound")?;
        let (socket, _, largest): (zvariant::OwnedFd, u16, u16) = answer.body().deserialize()?;
        *feed.began.lock().unwrap() = now();
        let ended = || stop.load(Ordering::Relaxed) || feed.cut.load(Ordering::Relaxed);
        send_all(socket.into(), largest.into(), place.format, render, &ended)?;
        ensure!(stop.load(Ordering::Relaxed), "The speaker stopped taking sound");
        Ok(())
    };
    let result = play();
    // Also when it did not work out, because the speaker may still be about to agree. BlueZ answers once
    // the speaker has confirmed that it stopped.
    match call("Release") {
        Ok(_) | Err(zbus::Error::MethodError(..)) => place.feeds.end(&place.transport),
        // Without an answer the speaker may still be about to stop, so its place must not be withdrawn.
        Err(e) => log::warn!("{address} did not confirm that it stopped: {e}"),
    }
    result
}

fn send_all(
    socket: OwnedFd,
    largest: usize,
    format: Format,
    render: &mut Render,
    ended: &dyn Fn() -> bool,
) -> Result<()> {
    /// Real-time transport header and the number of frames.
    const HEADER: usize = 13;
    let frames = (largest.saturating_sub(HEADER) / format.frame_bytes()).min(15);
    ensure!(frames > 0, "The connection is too narrow for sound");
    prepare(&socket, largest)?;
    let mut socket = std::fs::File::from(socket);
    let mut encoder = Encoder::new(format);
    let samples = frames * FRAME;
    let seconds = samples as f64 / f64::from(format.rate);
    let (mut sequence, mut sent) = (0u16, 0u32);
    let mut due = now() + LEAD;
    let mut block = vec![0.0f32; samples * 2];
    while !ended() {
        let early = due - LEAD - now();
        if early > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(early));
        } else if early < -HOPELESS {
            let skipped = (-early / seconds).ceil();
            due += skipped * seconds;
            sent = sent.wrapping_add(skipped as u32 * samples as u32);
        }
        block.fill(0.0);
        render(&mut block, due);
        let mut packet = Vec::with_capacity(largest);
        packet.extend([0x80, 0x60]);
        packet.extend(sequence.to_be_bytes());
        packet.extend(sent.to_be_bytes());
        packet.extend(1u32.to_be_bytes());
        packet.push(frames as u8);
        for frame in block.as_chunks::<2>().0.chunks_exact(FRAME) {
            encoder.encode(frame, &mut packet);
        }
        send(&mut socket, &packet)?;
        sequence = sequence.wrapping_add(1);
        sent = sent.wrapping_add(samples as u32);
        due += seconds;
    }
    Ok(())
}

/// Keep little sound waiting in the system, and give it right of way.
fn prepare(socket: &OwnedFd, largest: usize) -> Result<()> {
    let set = |option: libc::c_int, value: libc::c_int| {
        // Safety: the option's value is a plain integer that outlives the call.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                std::ptr::from_ref(&value).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        }
    };
    set(libc::SO_SNDBUF, (largest * 4) as libc::c_int);
    set(libc::SO_PRIORITY, 6);
    // Safety: only reads and sets flags of a descriptor that is open.
    let done = unsafe {
        let flags = libc::fcntl(socket.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(socket.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    ensure!(done, "The connection could not be set up");
    Ok(())
}

fn send(socket: &mut std::fs::File, packet: &[u8]) -> Result<()> {
    for attempt in 0..2 {
        match socket.write(packet) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock && attempt == 0 => {
                let mut wait = libc::pollfd { fd: socket.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                // Safety: one valid descriptor to wait for.
                unsafe { libc::poll(&mut wait, 1, CONGESTED_MS) };
                if wait.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    bail!("The speaker disconnected");
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) => return Err(e).context("The speaker disconnected"),
        }
    }
    log::debug!("the radio was too busy for a packet");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_format_is_agreed_with_any_ordinary_speaker() {
        // What nearly every speaker offers, and what one with less to spare might.
        assert_eq!(choose(&[0xFF, 0xFF, 2, 53]), Some(vec![0x12, 0x15, 2, 40]));
        assert_eq!(choose(&[0x2F, 0xFF, 2, 35]), Some(vec![0x22, 0x15, 2, 35]));
        assert_eq!(format(&[0x12, 0x15, 2, 40]), Some(Format { rate: 48_000, bitpool: 40 }));
        assert_eq!(format(&[0x22, 0x15, 2, 35]), Some(Format { rate: 44_100, bitpool: 35 }));
        // Only mono, or not SBC at all.
        assert_eq!(choose(&[0x18, 0xFF, 2, 53]), None);
        assert_eq!(choose(&[1, 2, 3]), None);
        assert_eq!(format(&[0x21, 0x15, 2, 53]), None);
    }
}

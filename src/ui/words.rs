//! What the window says, and what it suggests to do next.

use crate::engine::{INAUDIBLE, Source, SpeakerView, State, Timing, Together, View};

/// How something is, and with that its colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Fine,
    /// Somebody should look here.
    Look,
}

use Tone::{Fine, Look, Plain};

/// The next step. The button for it is the only blue one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Connect,
    Start,
    LineUp,
}

pub fn ready(view: &View) -> usize {
    view.speakers.iter().filter(|s| s.state == State::Ready).count()
}

pub fn any_on(view: &View) -> bool {
    view.speakers.iter().any(|s| s.settings.enabled)
}

/// The speakers that can be measured.
pub fn to_line_up(view: &View) -> impl Iterator<Item = &SpeakerView> {
    view.speakers.iter().filter(|s| s.state == State::Ready && s.settings.line_up)
}

/// There is something to line up with something else.
pub fn several(view: &View) -> bool {
    to_line_up(view).count() > 1
}

/// The speakers that are not in time with the others.
pub fn lost(view: &View) -> Vec<&SpeakerView> {
    if several(view) { to_line_up(view).filter(|s| !s.timing.lined_up()).collect() } else { vec![] }
}

/// Those that will not find their place by themselves.
fn need_lining_up(view: &View) -> bool {
    lost(view).iter().any(|s| !s.finding)
}

/// The microphone could not hear it. Only the speaker's own volume matters, because Syncly plays its chirps in
/// full whatever it turns down itself.
pub fn too_quiet(speaker: &SpeakerView, view: &View) -> bool {
    let takes_part = speaker.state == State::Ready && speaker.settings.line_up && !speaker.muted;
    let own = view.preferences.own_volume && speaker.own_volume;
    takes_part && own && speaker.settings.volume < INAUDIBLE
}

pub fn status(speaker: &SpeakerView, view: &View) -> (&'static str, Tone) {
    match (&speaker.state, speaker.timing) {
        (State::Off, _) => ("Off", Plain),
        (State::Starting, _) => ("Connecting", Plain),
        (State::Away, _) => ("Not connected", Plain),
        (State::Failed(_), _) => ("Not working", Look),
        (State::Ready, _) if speaker.muted => ("Muted", Look),
        (State::Ready, _) if !speaker.settings.line_up => ("Not lined up with the others", Plain),
        (State::Ready, _) if speaker.chirping => ("Listening now", Fine),
        (State::Ready, _) if view.measuring.is_some() => ("Lining up", Plain),
        (State::Ready, _) if too_quiet(speaker, view) => ("Too quiet to line up", Look),
        (State::Ready, Timing::Measured) => ("Lined up", Fine),
        // Alone it has nobody to be out of step with.
        (State::Ready, Timing::ForNow | Timing::NotHeard | Timing::Unsteady) if !several(view) => ("On", Plain),
        (State::Ready, Timing::ForNow) => ("Lined up for now", Look),
        (State::Ready, Timing::NotHeard) => ("Not heard by the microphone", Look),
        (State::Ready, Timing::Unsteady) => ("Timing kept changing", Look),
        (State::Ready, Timing::Unknown) if speaker.finding && view.source.is_some() => ("Finding its place", Plain),
        (State::Ready, Timing::Unknown) if speaker.finding => ("Will line up with the music", Plain),
        (State::Ready, Timing::Unknown) if several(view) => ("Needs lining up", Look),
        (State::Ready, Timing::Unknown) => ("On", Plain),
    }
}

/// What is going on, and a line about it. `silent` is when nothing has been heard for a while.
pub fn headline(view: &View, silent: bool) -> (String, String, Tone) {
    let says = |headline: &str, line: &str| (headline.to_owned(), line.to_owned(), Plain);
    if let Some((step, _)) = &view.measuring {
        return says("Lining up", step);
    }
    if !any_on(view) {
        return if view.speakers.iter().any(|s| s.bluetooth) {
            says("Turn on a speaker", "Then press Start and play something")
        } else {
            says("Connect a speaker", "It shows up here by itself")
        };
    }
    match view.source {
        None if need_lining_up(view) => says("Ready to play", "Line them up, then press Start"),
        None => says("Ready to play", "Press Start, then play anything"),
        Some(_) if ready(view) == 0 => says("Waiting for a speaker", "It plays as soon as one connects"),
        Some(Source::Computer) if view.waiting && cfg!(target_os = "macos") => {
            says("Starting", "If macOS asks to record system audio, allow it")
        }
        Some(Source::Computer) if view.waiting => says("Starting", "Taking over this computer’s sound"),
        Some(Source::Beat) => says("Playing the test beat", "One clean knock means they are together"),
        Some(Source::Computer) => {
            let count = ready(view);
            let headline = format!("Playing on {count} speaker{}", if count == 1 { "" } else { "s" });
            let (line, tone) = if silent { (no_sound().to_owned(), Plain) } else { while_playing(view) };
            (headline, line, tone)
        }
    }
}

fn no_sound() -> &'static str {
    if cfg!(target_os = "macos") {
        "No sound yet. Play something. If this stays, allow Syncly under System Settings, Privacy & Security, Screen \
         & System Audio Recording, then quit and reopen it."
    } else {
        "No sound yet. Play something in any app."
    }
}

fn while_playing(view: &View) -> (String, Tone) {
    let find = |what: &dyn Fn(&SpeakerView) -> bool| view.speakers.iter().find(|s| what(s)).map(|s| &s.settings.name);
    if let Some(name) = find(&|s| s.state == State::Ready && s.muted) {
        // Its slider only brings the sound back while it moves the speaker's own volume.
        let how = if view.preferences.own_volume { "Move its slider" } else { "Unmute it in the sound settings" };
        return (format!("{name} is muted. {how}"), Look);
    }
    if let Some(name) = find(&|s| matches!(s.state, State::Failed(_))) {
        return (format!("{name} is not working"), Look);
    }
    if let Some(name) = find(&|s| s.state == State::Away) {
        return (format!("{name} is missing"), Look);
    }
    let lost = lost(view);
    match &lost[..] {
        [] if several(view) && to_line_up(view).any(|s| s.timing == Timing::ForNow) => {
            ("Lined up for now".to_owned(), Look)
        }
        // What the microphone notices meanwhile is said where that is switched on.
        [] if several(view) && view.live.as_ref().is_none_or(|(_, how)| *how == Together::Fine) => {
            ("All together".to_owned(), Fine)
        }
        [] => (String::new(), Plain),
        [first, ..] if !need_lining_up(view) => (format!("{} is finding its place", first.settings.name), Plain),
        [only] => (format!("{} may echo until you line up", only.settings.name), Look),
        _ => ("They may echo until you line up".to_owned(), Look),
    }
}

/// What to do next. Never two things at a time.
pub fn next(view: &View, just_lined_up: bool) -> Option<Next> {
    if view.measuring.is_some() || just_lined_up || need_lining_up(view) {
        Some(Next::LineUp)
    } else if !any_on(view) {
        view.speakers.iter().all(|s| !s.bluetooth).then_some(Next::Connect)
    } else {
        view.source.is_none().then_some(Next::Start)
    }
}

/// The line under the button that lines the speakers up. This is where the engine's notices go.
pub fn hint(view: &View, notice_is_old: bool) -> (&str, Tone) {
    let notice = view.notice.as_ref().filter(|n| !(notice_is_old && n.lined_up()));
    if let Some(notice) = notice.filter(|n| n.problem || view.measuring.is_none()) {
        return (&notice.text, if notice.problem { Look } else { Fine });
    }
    if view.measuring.is_some() {
        return ("Keep quiet. Each speaker chirps in turn", Plain);
    }
    let text = if !several(view) {
        let chosen = view.speakers.iter().filter(|s| s.settings.enabled && s.settings.line_up).count();
        if chosen > 1 { "Waiting for a second speaker" } else { "Turn on two or more speakers first" }
    } else if need_lining_up(view) {
        "Takes about a minute. Do it where you will listen"
    } else if !lost(view).is_empty() {
        "Syncly listens to the music and puts it back by itself"
    } else {
        "Do it again if you move the computer or hear an echo"
    };
    (text, Plain)
}

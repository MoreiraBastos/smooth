//! What is playing, from whichever app plays it.
use crate::image::{self, Pixels};
use crate::Post;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::Instant;
use windows::core::*;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Storage::Streams::*;

type Session = GlobalSystemMediaTransportControlsSession;
type Manager = GlobalSystemMediaTransportControlsSessionManager;

#[derive(Clone, Debug)]
pub struct Track {
    pub app: String,
    pub title: String,
    pub artist: String,
    pub cover: Option<Arc<Pixels>>,
    pub playing: bool,
    /// Seconds at the moment `at`.
    pub position: f64,
    pub duration: f64,
    pub at: Instant,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_seek: bool,
    /// How many apps offer something to play.
    pub sources: usize,
}
impl Track {
    pub fn now(&self) -> f64 {
        let p = self.position + if self.playing { self.at.elapsed().as_secs_f64() } else { 0.0 };
        if self.duration > 0.0 {
            p.min(self.duration)
        } else {
            p
        }
    }
}
impl PartialEq for Track {
    fn eq(&self, o: &Self) -> bool {
        let same_cover = match (&self.cover, &o.cover) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        same_cover
            && (&self.app, &self.title, &self.artist, self.playing, self.duration, self.can_next, self.can_prev, self.can_seek, self.sources)
                == (&o.app, &o.title, &o.artist, o.playing, o.duration, o.can_next, o.can_prev, o.can_seek, o.sources)
            && (self.now() - o.now()).abs() < 1.5
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd {
    /// Sessions came or went; look again.
    Sessions,
    /// Something about the current one changed.
    Changed,
    /// Title or cover changed.
    Song,
    Toggle,
    Next,
    Prev,
    Seek(f64),
    /// Follow the next app that has something to play.
    Other,
    Players,
    Preview(u64, Button),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Previous,
    Play,
    Pause,
    Next,
}

/// Window previews need only the transport state, even for players that are not current.
#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub key: u64,
    pub app: String,
    pub playing: bool,
    pub can_play_pause: bool,
    pub can_prev: bool,
    pub can_next: bool,
}

// Match by session identity, never by application name. Two tabs can have the
// same app id. Moving a live entry preserves both its subscription and preview key.
fn reconcile<S, T>(entries: &mut Vec<T>, sessions: &[S], matches: impl Fn(&T, &S) -> bool, mut create: impl FnMut(&S) -> Option<T>) {
    let mut old = std::mem::take(entries);
    for session in sessions {
        if entries.iter().any(|entry| matches(entry, session)) {
            continue;
        }
        if let Some(index) = old.iter().position(|entry| matches(entry, session)) {
            entries.push(old.swap_remove(index));
        } else if let Some(entry) = create(session) {
            entries.push(entry);
        }
    }
}

struct Transport {
    key: u64,
    app: String,
    playback: Subscription<Session>,
}
impl Transport {
    fn new(key: u64, session: Session, tx: &Sender<Cmd>) -> Result<Self> {
        let app = session.SourceAppUserModelId()?.to_string();
        let tx = tx.clone();
        let token = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            let _ = tx.send(Cmd::Players);
            Ok(())
        }))?;
        let playback = Subscription { source: session, token, remove: Session::RemovePlaybackInfoChanged };
        Ok(Self { key, app, playback })
    }

    fn state(&self) -> Result<Player> {
        let info = self.playback.source.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        Ok(Player {
            key: self.key,
            app: self.app.clone(),
            playing,
            can_play_pause: c.IsPlayPauseToggleEnabled()? || if playing { c.IsPauseEnabled()? } else { c.IsPlayEnabled()? },
            can_prev: c.IsPreviousEnabled()?,
            can_next: c.IsNextEnabled()?,
        })
    }

    fn press(&self, button: Button) -> Result<()> {
        let s = &self.playback.source;
        let info = s.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        match button {
            Button::Previous if c.IsPreviousEnabled()? => {
                s.TrySkipPreviousAsync()?;
            }
            Button::Next if c.IsNextEnabled()? => {
                s.TrySkipNextAsync()?;
            }
            Button::Pause if playing && c.IsPauseEnabled()? => {
                s.TryPauseAsync()?;
            }
            Button::Play if !playing && c.IsPlayEnabled()? => {
                s.TryPlayAsync()?;
            }
            Button::Play | Button::Pause if playing == (button == Button::Pause) && c.IsPlayPauseToggleEnabled()? => {
                s.TryTogglePlayPauseAsync()?;
            }
            _ => {}
        }
        Ok(())
    }
}

const TICKS: f64 = 1e7;

fn cover(r: &IRandomAccessStreamReference) -> Option<Pixels> {
    let s = r.OpenReadAsync().ok()?.join().ok()?;
    let n = s.Size().ok()?;
    if n == 0 || n > 20_000_000 {
        return None;
    }
    let rd = DataReader::CreateDataReader(&s.GetInputStreamAt(0).ok()?).ok()?;
    rd.LoadAsync(n as u32).ok()?.join().ok()?;
    let mut b = vec![0u8; n as usize];
    rd.ReadBytes(&mut b).ok()?;
    image::decode(&b, 400).ok()
}

// Keep a guard from the first successful registration. Later failures must
// revoke the earlier tokens too. Zero is a valid token.
struct Subscription<S> {
    source: S,
    token: i64,
    remove: fn(&S, i64) -> Result<()>,
}
impl<S> Drop for Subscription<S> {
    fn drop(&mut self) {
        let _ = (self.remove)(&self.source, self.token);
    }
}

struct Watch {
    song: Subscription<Session>,
    _timeline: Subscription<Session>,
    fallback: Option<Subscription<Session>>,
}
impl Watch {
    fn new(session: Session, tx: &Sender<Cmd>, fallback: bool) -> Result<Watch> {
        let send = tx.clone();
        let token = session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Song);
            Ok(())
        }))?;
        let song = Subscription { source: session.clone(), token, remove: Session::RemoveMediaPropertiesChanged };
        let send = tx.clone();
        let token = session.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Changed);
            Ok(())
        }))?;
        let timeline = Subscription { source: session.clone(), token, remove: Session::RemoveTimelinePropertiesChanged };
        // Transport sends Players, which also refreshes the current track.
        // GetCurrentSession can briefly return a session outside GetSessions.
        let fallback = if fallback {
            let send = tx.clone();
            let token = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                let _ = send.send(Cmd::Changed);
                Ok(())
            }))?;
            Some(Subscription { source: session, token, remove: Session::RemovePlaybackInfoChanged })
        } else {
            None
        };
        Ok(Watch { song, _timeline: timeline, fallback })
    }

    fn session(&self) -> &Session {
        &self.song.source
    }
}

fn read(s: &Session, song: &(String, String, Option<Arc<Pixels>>), sources: usize) -> Result<Track> {
    let i = s.GetPlaybackInfo()?;
    let c = i.Controls()?;
    let t = s.GetTimelineProperties()?;
    let playing = i.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
    let end = t.EndTime()?.Duration as f64 / TICKS - t.StartTime()?.Duration as f64 / TICKS;
    // The position is as old as its timestamp says.
    let stamp = t.LastUpdatedTime()?.UniversalTime as f64 / TICKS - 11_644_473_600.0;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let age = if playing && stamp > 1e9 { (now - stamp).clamp(0.0, 6.0 * 3600.0) } else { 0.0 };
    Ok(Track {
        app: s.SourceAppUserModelId()?.to_string(),
        title: song.0.clone(),
        artist: song.1.clone(),
        cover: song.2.clone(),
        playing,
        position: (t.Position()?.Duration as f64 / TICKS + age).max(0.0),
        duration: end.max(0.0),
        at: Instant::now(),
        can_next: c.IsNextEnabled()?,
        can_prev: c.IsPreviousEnabled()?,
        can_seek: c.IsPlaybackPositionEnabled()? && end > 0.0,
        sources,
    })
}

// Only collapse adjacent notifications of the same kind. Never swallow a
// button press, reorder a session change or starve the worker under load.
fn next_cmd(rx: &std::sync::mpsc::Receiver<Cmd>, pending: &mut Option<Cmd>) -> Option<Cmd> {
    let cmd = pending.take().or_else(|| rx.recv().ok())?;
    if matches!(cmd, Cmd::Changed | Cmd::Players | Cmd::Sessions | Cmd::Song) {
        for _ in 0..63 {
            let Ok(next) = rx.try_recv() else { break };
            if next != cmd {
                *pending = Some(next);
                break;
            }
        }
    }
    Some(cmd)
}

pub fn start(post: Post<Option<Track>>, post_players: Post<Vec<Player>>) -> Sender<Cmd> {
    let (tx, rx) = channel();
    let own = tx.clone();
    crate::util::thread("media", move || {
        let Ok(m) = Manager::RequestAsync().and_then(|a| a.join()) else { return };
        let send = own.clone();
        let _ = m.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Sessions);
            Ok(())
        }));
        let send = own.clone();
        let _ = m.SessionsChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Sessions);
            Ok(())
        }));
        let mut watch: Option<Watch> = None;
        let mut picked: Option<String> = None;
        let mut song = (String::new(), String::new(), None);
        let mut last: Option<Track> = None;
        let mut pending = Some(Cmd::Sessions);
        let mut transports = Vec::new();
        let mut players = Vec::new();
        let mut sequence = 0;
        let mut all: Vec<Session> = vec![];
        while let Some(mut cmd) = next_cmd(&rx, &mut pending) {
            if cmd == Cmd::Sessions {
                if let Ok(sessions) = m.GetSessions() {
                    all = sessions.into_iter().collect();
                    reconcile(
                        &mut transports,
                        &all,
                        |p: &Transport, s| p.playback.source == *s,
                        |s| {
                            sequence += 1;
                            Transport::new(sequence, s.clone(), &own).ok()
                        },
                    );
                }
            }
            if let Cmd::Preview(key, button) = cmd {
                if let Some(p) = transports.iter().find(|p| p.key == key) {
                    let _ = p.press(button);
                }
            }
            if matches!(cmd, Cmd::Sessions | Cmd::Players) {
                let next: Vec<_> = transports.iter().filter_map(|p| p.state().ok()).collect();
                if players != next {
                    players = next;
                    post_players(players.clone());
                }
            }
            let name = |s: &Session| s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
            if cmd == Cmd::Other && all.len() > 1 {
                let at = watch.as_ref().and_then(|w| all.iter().position(|s| name(s) == name(w.session()))).unwrap_or(0);
                picked = Some(name(&all[(at + 1) % all.len()]));
            }
            if matches!(cmd, Cmd::Sessions | Cmd::Other) || watch.is_none() {
                let chosen = picked.as_ref().and_then(|p| all.iter().find(|s| name(s) == *p).cloned()).or_else(|| m.GetCurrentSession().ok());
                let fallback = chosen.as_ref().is_some_and(|s| !transports.iter().any(|p| p.playback.source == *s));
                let same = matches!((&watch, &chosen), (Some(w), Some(c)) if w.session() == c && w.fallback.is_some() == fallback);
                if !same {
                    drop(watch.take());
                    song = Default::default();
                    watch = chosen.and_then(|c| Watch::new(c, &own, fallback).ok());
                    cmd = Cmd::Song;
                }
            }
            if let Some(w) = &watch {
                let s = w.session();
                let _ = match cmd {
                    Cmd::Toggle => s.TryTogglePlayPauseAsync().map(|_| ()),
                    Cmd::Next => s.TrySkipNextAsync().map(|_| ()),
                    Cmd::Prev => s.TrySkipPreviousAsync().map(|_| ()),
                    Cmd::Seek(t) => s.TryChangePlaybackPositionAsync((t * TICKS) as i64).map(|_| ()),
                    _ => Ok(()),
                };
                if cmd == Cmd::Song {
                    if let Ok(p) = s.TryGetMediaPropertiesAsync().and_then(|a| a.join()) {
                        let title = p.Title().map(|t| t.to_string()).unwrap_or_default();
                        let artist = p.Artist().map(|t| t.to_string()).unwrap_or_default();
                        let new = p.Thumbnail().ok().and_then(|t| cover(&t));
                        // Keep the same picture object when nothing changed, so nothing is redrawn.
                        let keep = song.0 == title && song.1 == artist && song.2.as_deref() == new.as_ref();
                        if !keep {
                            song = (title, artist, new.map(Arc::new));
                        }
                    }
                }
            } else {
                song = Default::default();
            }
            let now = watch.as_ref().and_then(|w| read(w.session(), &song, all.len()).ok()).filter(|t| !t.title.is_empty());
            if now != last {
                last = now.clone();
                post(now);
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn repeated_scans_preserve_keys_and_replacements_get_new_keys() {
        let mut entries = Vec::new();
        let mut key = 0;
        let mut scan = |entries: &mut Vec<(u32, u32)>, sessions: &[u32]| {
            reconcile(
                entries,
                sessions,
                |entry, id| entry.0 == *id,
                |id| {
                    key += 1;
                    Some((*id, key))
                },
            );
        };
        for _ in 0..1000 {
            scan(&mut entries, &[10, 20, 10]);
            scan(&mut entries, &[20, 10]);
        }
        assert_eq!(entries, [(20, 2), (10, 1)]);
        scan(&mut entries, &[20]);
        scan(&mut entries, &[10, 20]);
        assert_eq!(entries, [(10, 3), (20, 2)]);
    }

    #[test]
    fn partial_registration_revokes_each_success_once() {
        let removed = RefCell::new(Vec::<i64>::new());
        let subscribe = |token| Subscription {
            source: &removed,
            token,
            remove: |log, token| {
                log.borrow_mut().push(token);
                Ok(())
            },
        };
        let register = |third: Option<i64>| {
            let first = subscribe(0);
            let second = subscribe(1);
            let last = subscribe(third?);
            Some((first, second, last))
        };
        assert!(register(None).is_none());
        assert_eq!(*removed.borrow(), [1, 0]);
        removed.borrow_mut().clear();
        drop(register(Some(2)));
        assert_eq!(*removed.borrow(), [0, 1, 2]);
    }

    #[test]
    fn bursts_do_not_swallow_user_commands_or_other_events() {
        use Cmd::*;
        let (tx, rx) = channel();
        for cmd in [Players, Players, Song, Song, Next, Next, Sessions, Sessions, Changed, Toggle] {
            tx.send(cmd).unwrap();
        }
        drop(tx);
        let mut pending = None;
        let commands: Vec<_> = std::iter::from_fn(|| next_cmd(&rx, &mut pending)).collect();
        assert_eq!(commands, [Players, Song, Next, Next, Sessions, Changed, Toggle]);
    }
}

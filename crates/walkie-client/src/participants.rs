// Live room state is deliberately separate from the persistent message cache.
use crate::{Member, VoiceParticipant};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use walkie_voice::{VoiceHandle, VoiceStatus};

#[derive(Default)]
struct Peer {
    muted: Option<bool>,
    active: Option<Instant>,
}
#[derive(Default)]
pub struct Participants {
    pub generation: u64,
    connected: bool,
    peers: BTreeMap<String, Peer>,
    pub members: Vec<Member>,
    pub me: Member,
    pub handle: Option<VoiceHandle>,
}
impl Participants {
    pub fn reset(&mut self, generation: u64) {
        self.generation = generation;
        self.connected = false;
        self.peers.clear();
        self.handle = None;
    }
    pub fn event(&mut self, generation: u64, event: &VoiceStatus) {
        if generation == 0 || generation != self.generation {
            return;
        }
        match event {
            VoiceStatus::Connected => self.connected = true,
            VoiceStatus::Disconnected => self.reset(0),
            VoiceStatus::PeerJoined(id) => {
                if self.peers.len() < 32 {
                    self.peers.entry(id.clone()).or_default();
                }
            }
            VoiceStatus::PeerLeft(id) => {
                self.peers.remove(id);
            }
            VoiceStatus::PeerMuted(id, muted) => {
                if let Some(peer) = self.peers.get_mut(id) {
                    peer.muted = Some(*muted);
                    if *muted {
                        peer.active = None;
                    }
                }
            }
            _ => {}
        }
    }
    pub fn audio(&mut self, generation: u64, id: &str, samples: &[i16]) -> bool {
        if generation == 0 || generation != self.generation {
            return false;
        }
        if let Some(peer) = self.peers.get_mut(id) {
            if walkie_voice::is_speech(samples) {
                peer.active = Some(Instant::now());
            }
        }
        true
    }
    pub fn rows(&self, mic: bool) -> Vec<VoiceParticipant> {
        if !self.connected {
            return vec![];
        }
        let mut rows = vec![row(
            &self.me.name,
            true,
            Some(!mic),
            mic && self.handle.as_ref().is_some_and(|h| h.is_speaking()),
        )];
        for (identity, peer) in &self.peers {
            // Authenticated discovery binds the member prefix to a peer session.
            // Never accept a display name claimed by a remote media publisher.
            let Some(member) = self
                .members
                .iter()
                .find(|m| matches_identity(&m.id, identity))
            else {
                continue;
            };
            let speaking = peer.muted != Some(true)
                && peer
                    .active
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(400));
            rows.push(row(&member.name, false, peer.muted, speaking));
        }
        rows
    }
}
fn matches_identity(member: &str, identity: &str) -> bool {
    identity
        .strip_prefix(member)
        .and_then(|s| s.strip_prefix('-'))
        .is_some_and(|suffix| suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
}
pub(crate) fn initials(name: &str) -> String {
    let letters: String = name
        .split_whitespace()
        .take(2)
        .filter_map(|s| s.chars().next())
        .collect::<String>()
        .to_uppercase()
        .chars()
        .take(2)
        .collect();
    if letters.is_empty() {
        "?".into()
    } else {
        letters
    }
}
fn row(name: &str, me: bool, muted: Option<bool>, speaking: bool) -> VoiceParticipant {
    VoiceParticipant {
        name: if me {
            format!("{name} (you)")
        } else {
            name.into()
        }
        .into(),
        initials: initials(name).into(),
        muted: muted == Some(true),
        speaking,
        detail: if muted == Some(true) {
            "Muted"
        } else if speaking {
            "Speaking"
        } else if muted.is_some() {
            "Listening"
        } else {
            "Connected"
        }
        .into(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verifies_exact_member_identity_not_a_similar_prefix() {
        assert!(matches_identity("kid", "kid-0123456789abcdef"));
        assert!(!matches_identity("kid", "kid-other-0123456789abcdef"));
        assert!(!matches_identity("kid", "kid-pretend"));
    }
    #[test]
    fn room_lifecycle_mute_activity_and_stale_events() {
        let mut p = Participants::default();
        p.me.name = "Parent".into();
        p.members = vec![Member {
            id: "kid".into(),
            name: "Test Kid".into(),
            role: "member".into(),
        }];
        p.reset(2);
        let id = "kid-0123456789abcdef".to_string();
        p.event(1, &VoiceStatus::Connected);
        assert!(p.rows(false).is_empty());
        p.event(2, &VoiceStatus::Connected);
        p.event(2, &VoiceStatus::PeerJoined(id.clone()));
        assert_eq!(p.rows(false).len(), 2);
        assert!(!p.audio(1, &id, &[1000; 320]));
        assert!(!p.rows(false)[1].speaking);
        assert!(p.audio(2, &id, &[1000; 320]));
        assert!(p.rows(false)[1].speaking);
        p.peers.get_mut(&id).unwrap().active = Some(Instant::now() - Duration::from_secs(1));
        assert!(!p.rows(false)[1].speaking);
        p.event(2, &VoiceStatus::PeerMuted(id.clone(), true));
        assert!(p.rows(false)[1].muted);
        p.event(2, &VoiceStatus::PeerLeft(id.clone()));
        assert_eq!(p.rows(false).len(), 1);
        p.event(2, &VoiceStatus::Disconnected);
        assert!(!p.audio(2, &id, &[1000; 320]));
        assert!(!p.audio(0, &id, &[1000; 320]));
        p.reset(3);
        assert!(!p.audio(2, &id, &[1000; 320]));
        assert!(p.rows(false).is_empty());
    }
    #[test]
    fn extracts_initials_for_single_multi_and_empty_names() {
        assert_eq!(initials("Parent"), "P");
        assert_eq!(initials("Test Kid"), "TK");
        assert_eq!(initials("mary jane watson"), "MJ");
        assert_eq!(initials("   "), "?");
        assert_eq!(initials(""), "?");
    }
}

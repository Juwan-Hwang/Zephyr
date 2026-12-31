//! Restricted unary gRPC messages for the pinned Xray API. Method names,
//! members and wire tags never come from the `WebView`. The transport checks
//! OS peer identity, deadlines and gRPC status before passing bytes here.
use prost::Message;
use std::{collections::BTreeSet, sync::Arc};

// Field numbers from XTLS/Xray-core v26.12.22 app/{router,proxyman,stats}/
// command/command.proto and core/configpb/config.proto. Deliberately do not
// decode or export any outbound settings (they can contain credentials).
#[derive(Message)]
struct Tag {
    #[prost(string, tag = "1")]
    value: String,
}
#[derive(Message)]
struct Handlers {
    #[prost(message, repeated, tag = "1")]
    entries: Vec<Tag>,
}
#[derive(Message)]
struct Override {
    #[prost(string, tag = "2")]
    target: String,
}
#[derive(Message)]
struct Candidates {
    #[prost(string, repeated, tag = "1")]
    tags: Vec<String>,
}
#[derive(Message)]
struct Balancer {
    #[prost(message, optional, tag = "5")]
    pinned: Option<Override>,
    #[prost(message, optional, tag = "6")]
    candidates: Option<Candidates>,
}
#[derive(Message)]
struct Info {
    #[prost(message, optional, tag = "1")]
    balancer: Option<Balancer>,
}
#[derive(Message)]
struct Change {
    #[prost(string, tag = "1")]
    group: String,
    #[prost(string, tag = "2")]
    target: String,
}
#[derive(Message)]
struct Stats {
    #[prost(uint32, tag = "1")]
    goroutines: u32,
}

/// One request to a known local service. No user-defined methods, headers,
/// compression, streams, resets of traffic counters or handler mutations.
pub struct Call {
    method: &'static str,
    payload: Vec<u8>,
    write: bool,
}

impl Call {
    pub const LIMIT: usize = 1024 * 1024;

    const fn new(method: &'static str, payload: Vec<u8>, write: bool) -> Self {
        Self {
            method,
            payload,
            write,
        }
    }
    #[must_use]
    pub const fn path(&self) -> &'static str {
        self.method
    }
    #[must_use]
    pub const fn writes(&self) -> bool {
        self.write
    }
    #[must_use]
    pub fn frame(&self) -> Option<Vec<u8>> {
        if self.payload.len() > Self::LIMIT {
            return None;
        }
        let mut frame = vec![0];
        frame.extend_from_slice(&u32::try_from(self.payload.len()).ok()?.to_be_bytes());
        frame.extend_from_slice(&self.payload);
        Some(frame)
    }
    #[must_use]
    pub const fn stats() -> Self {
        Self::new(
            "/xray.app.stats.command.StatsService/GetSysStats",
            Vec::new(),
            false,
        )
    }
    #[must_use]
    pub const fn handlers() -> Self {
        Self::new(
            "/xray.app.proxyman.command.HandlerService/ListOutbounds",
            Vec::new(),
            false,
        )
    }
}

fn payload(frame: &[u8]) -> Option<&[u8]> {
    let [0, a, b, c, d, rest @ ..] = frame else {
        return None;
    };
    let size = usize::try_from(u32::from_be_bytes([*a, *b, *c, *d])).ok()?;
    (size == rest.len() && size <= Call::LIMIT).then_some(rest)
}

#[must_use]
pub fn stats_ready(frame: &[u8]) -> bool {
    payload(frame)
        .and_then(|bytes| Stats::decode(bytes).ok())
        .is_some_and(|s| s.goroutines > 0)
}

#[must_use]
pub fn acknowledged(frame: &[u8]) -> bool {
    payload(frame) == Some(&[])
}

fn tag_ok(tag: &str) -> bool {
    !tag.is_empty() && tag.len() <= 1024 && !tag.chars().any(char::is_control)
}

/// Bind all resolved prefixes to one exact set of delivered outbound tags.
/// A selector must name a single handler even after nested group expansion.
#[derive(Clone)]
pub struct Group {
    tag: String,
    members: Vec<String>,
    handlers: Arc<BTreeSet<String>>,
}

impl Group {
    #[must_use]
    pub fn checked(tag: String, members: Vec<String>, handlers: BTreeSet<String>) -> Option<Self> {
        Self::shared(tag, members, Arc::new(handlers))
    }

    pub(super) fn shared(
        tag: String,
        members: Vec<String>,
        handlers: Arc<BTreeSet<String>>,
    ) -> Option<Self> {
        if !tag_ok(&tag)
            || members.len() < 2
            || members.len() > handlers.len()
            || !handlers.iter().all(|name| tag_ok(name))
            || members.iter().collect::<BTreeSet<_>>().len() != members.len()
            || members.iter().any(|member| {
                !handlers.contains(member)
                    || handlers
                        .range(member.clone()..)
                        .nth(1)
                        .is_some_and(|other| other.starts_with(member))
            })
        {
            return None;
        }
        Some(Self {
            tag,
            members,
            handlers,
        })
    }
    #[must_use]
    pub fn read(&self) -> Call {
        Call::new(
            "/xray.app.router.command.RoutingService/GetBalancerInfo",
            Tag {
                value: self.tag.clone(),
            }
            .encode_to_vec(),
            false,
        )
    }
    /// Missing override information is not evidence of automatic selection.
    /// A partial or dynamic list is not enough to authorize a write.
    #[must_use]
    pub fn observe(&self, handlers: &[u8], info: &[u8]) -> Option<Observation<'_>> {
        let names = Handlers::decode(payload(handlers)?).ok()?.entries;
        if names.len() != self.handlers.len()
            || names.into_iter().map(|h| h.value).collect::<BTreeSet<_>>() != *self.handlers
        {
            return None;
        }
        let balancer = Info::decode(payload(info)?).ok()?.balancer?;
        let actual = balancer.candidates?.tags;
        if actual.len() != self.members.len()
            || actual.iter().collect::<BTreeSet<_>>()
                != self.members.iter().collect::<BTreeSet<_>>()
        {
            return None;
        }
        let target = balancer.pinned?.target;
        let selected = if target.is_empty() {
            None
        } else {
            Some(self.members.iter().position(|name| *name == target)?)
        };
        Some(Observation {
            group: self,
            selected,
        })
    }
}

pub struct Observation<'a> {
    group: &'a Group,
    selected: Option<usize>,
}
impl Observation<'_> {
    #[must_use]
    pub const fn selected(&self) -> Option<usize> {
        self.selected
    }

    /// Only indices into this observed group can become target tags. A reset
    /// is explicit. The caller must observe again after any successful write.
    #[must_use]
    pub fn change(&self, selection: Option<usize>) -> Option<Call> {
        let target = match selection {
            Some(index) => self.group.members.get(index)?.clone(),
            None => String::new(),
        };
        Some(Call::new(
            "/xray.app.router.command.RoutingService/OverrideBalancerTarget",
            Change {
                group: self.group.tag.clone(),
                target,
            }
            .encode_to_vec(),
            true,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(message: &impl Message) -> Vec<u8> {
        Call::new("fixture", message.encode_to_vec(), false)
            .frame()
            .unwrap_or_default()
    }

    fn tags(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_owned()).collect()
    }

    fn handlers(names: &[&str]) -> Vec<u8> {
        reply(&Handlers {
            entries: tags(names).into_iter().map(|value| Tag { value }).collect(),
        })
    }

    fn info(names: &[&str], target: Option<&str>) -> Vec<u8> {
        reply(&Info {
            balancer: Some(Balancer {
                candidates: Some(Candidates { tags: tags(names) }),
                pinned: target.map(|t| Override {
                    target: t.to_owned(),
                }),
            }),
        })
    }

    #[test]
    fn exact_members_are_required_for_override_and_reset() -> Result<(), &'static str> {
        let members = ["a #1", "aa"];
        let all = ["a #1", "aa", "deny"];
        let group = Group::checked("g".into(), tags(&members), tags(&all).into_iter().collect())
            .ok_or("group")?;
        let live = handlers(&all);
        let automatic = info(&["aa", "a #1"], Some(""));
        let sample = group.observe(&live, &automatic).ok_or("read")?;
        assert_eq!(sample.selected(), None);
        assert!(sample.change(Some(2)).is_none());
        let request = sample.change(Some(1)).ok_or("write")?;
        assert!(request.writes());
        assert_eq!(request.payload, [10, 1, b'g', 18, 2, b'a', b'a']);
        let pinned = group
            .observe(&live, &info(&members, Some("aa")))
            .ok_or("pin")?;
        assert_eq!(pinned.selected(), Some(1));
        assert_eq!(pinned.change(None).ok_or("reset")?.payload, [10, 1, b'g']);
        for wrong in [
            info(&members, None),
            info(&members, Some("deny")),
            info(&["aa"], Some("")),
            info(&["aa", "aa"], Some("")),
        ] {
            assert!(group.observe(&live, &wrong).is_none());
        }
        for wrong in [
            handlers(&members),
            handlers(&["aa", "aa", "deny"]),
            handlers(&["aa", "a #1", "extra"]),
        ] {
            assert!(group.observe(&wrong, &automatic).is_none());
        }
        Ok(())
    }

    #[test]
    fn ambiguous_prefixes_and_bad_unary_frames_are_ineligible() {
        let all = ["a", "aa", "reject"];
        for values in [["a", "aa"], ["aa", "aa"], ["a #2", "aa"]] {
            assert!(Group::checked(
                "group".into(),
                tags(&values),
                tags(&all).into_iter().collect()
            )
            .is_none());
        }
        assert!(acknowledged(&[0; 5]));
        assert!(stats_ready(&[0, 0, 0, 0, 2, 8, 1]));
        for frame in [&[0; 4][..], &[1, 0, 0, 0, 0], &[0, 0, 0, 0, 1], &[0; 10]] {
            assert!(!acknowledged(frame));
            assert!(!stats_ready(frame));
        }
    }
}

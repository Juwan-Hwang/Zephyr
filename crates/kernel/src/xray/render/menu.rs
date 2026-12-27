//! Names are private session data. Intern them once so a nested balancer
//! referring to one long name cannot multiply its size across IPC.
use super::{BTreeMap, Config, Failure, Group, Projection, Target};
use crate::xray::groups::Selection;
use serde::Serialize;

#[derive(Serialize)]
pub struct Menu {
    names: Vec<String>,
    groups: Vec<Row>,
}

#[derive(Serialize)]
struct Row {
    slot: usize,
    name: usize,
    members: Vec<usize>,
    #[serde(flatten)]
    control: Control,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Control {
    Static { selected: usize },
    Balancer,
}

impl Menu {
    #[must_use]
    pub fn allows_static(&self, slot: usize, member: usize) -> bool {
        self.groups.iter().any(|row| {
            row.slot == slot
                && matches!(row.control, Control::Static { .. })
                && member < row.members.len()
        })
    }

    /// Preserve original positions for static choices, including nested groups.
    /// The temporary converter copy will replace them with private wire tags.
    pub(super) fn source(config: &Config) -> Result<Self, Failure> {
        let names: Vec<_> = ["DIRECT".to_owned(), "REJECT".to_owned()]
            .into_iter()
            .chain(config.proxies.iter().map(|node| node.name.clone()))
            .chain(config.groups.iter().map(|group| group.name.clone()))
            .collect();
        let by_name: BTreeMap<_, _> = names.iter().zip(0..).collect();
        let mut groups = Vec::new();
        for (slot, group) in config.groups.iter().enumerate() {
            let members = group
                .members
                .iter()
                .map(|name| by_name.get(name).copied().ok_or(Failure::Group(slot)))
                .collect::<Result<_, _>>()?;
            groups.push(Row {
                slot,
                name: *by_name.get(&group.name).ok_or(Failure::Group(slot))?,
                members,
                control: Control::Static { selected: 0 },
            });
        }
        Ok(Self { names, groups })
    }

    /// Only validated, expanded *handler* positions are RPC indices. An
    /// unsupported, single-member or unisolated group has no such control.
    pub(super) fn bind(
        &mut self,
        projection: &Projection,
        controls: &BTreeMap<usize, Group>,
    ) -> Result<(), Failure> {
        let mut visible = Vec::new();
        for mut row in self.groups.drain(..) {
            match projection.groups.get(row.slot).ok_or(Failure::Output)? {
                Selection::Static { selected } => {
                    row.control = Control::Static {
                        selected: *selected,
                    }
                }
                Selection::Balancer { members } if controls.contains_key(&row.slot) => {
                    row.control = Control::Balancer;
                    row.members = members
                        .iter()
                        .map(|target| match target {
                            Target::Direct => Ok(0),
                            Target::Reject => Ok(1),
                            Target::Node(index) if *index < projection.detours.len() => {
                                Ok(2 + index)
                            }
                            Target::Node(_) | Target::Balancer(_) => Err(Failure::Output),
                        })
                        .collect::<Result<_, _>>()?;
                }
                Selection::Single | Selection::Balancer { .. } => continue,
            }
            visible.push(row);
        }
        self.groups = visible;
        Ok(())
    }
}

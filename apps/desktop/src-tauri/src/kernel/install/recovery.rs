//! Local inventory has no execution authority. Only the installer can derive
//! member hashes from an archive matched against official metadata.
use super::{Installations, State};
use serde::Serialize;
use std::{path::Path, sync::Arc};
use zephyr_kernel::KernelKind;
use zephyr_kernel_install::{recover_updates, UpdateSlot};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UnverifiedUpdate {
    latest_tag: String,
    archive_sha256: String,
    cleanup_only: bool,
}

impl State {
    pub(super) fn pending_updates(&self, kind: KernelKind) -> Option<Vec<UnverifiedUpdate>> {
        Some(
            self.inventory
                .get(&kind)
                .and_then(|scan| scan.get())?
                .iter()
                .filter(|item| {
                    item.retired()
                        || !self
                            .updates
                            .get(&kind)
                            .and_then(|known| known.get(item.tag()))
                            .is_some_and(|known| {
                                known.receipt.archive_sha256() == item.archive_sha256()
                            })
                })
                .map(|item| UnverifiedUpdate {
                    latest_tag: item.tag().to_owned(),
                    archive_sha256: item.archive_sha256().to_owned(),
                    cleanup_only: item.retired(),
                })
                .collect(),
        )
    }
}

impl Installations {
    pub(super) async fn recover(
        &self,
        kind: KernelKind,
        directory: &Path,
    ) -> Result<(), &'static str> {
        let scan = {
            let mut state = self.0.lock().map_err(|_poison| "KERNEL_STORE_BUSY")?;
            Arc::clone(state.inventory.entry(kind).or_default())
        };
        scan.get_or_try_init(|| async {
            let root = directory.to_path_buf();
            tokio::task::spawn_blocking(move || recover_updates(&root, kind))
                .await
                .map_err(|_join| "KERNEL_STORE_UNAVAILABLE")?
                .map_err(|_error| "KERNEL_STORE_UNAVAILABLE")
        })
        .await?;
        Ok(())
    }
}

/// Re-scan after taking the removal slot. Never turn an IPC string into a
/// pathname, or let a stale cleanup request retire a fresh installation.
pub(super) fn select(
    root: &Path,
    kind: KernelKind,
    tag: &str,
    digest: Option<&str>,
    cleanup_only: Option<bool>,
) -> Result<UpdateSlot, &'static str> {
    let mut matches = recover_updates(root, kind)
        .map_err(|_error| "KERNEL_STORE_UNAVAILABLE")?
        .into_iter()
        .filter(|item| {
            item.tag() == tag
                && digest.is_none_or(|sha| item.archive_sha256() == sha)
                && cleanup_only.is_none_or(|retired| retired == item.retired())
        });
    let selected = matches.next().ok_or("KERNEL_BUILD_UNKNOWN")?;
    if matches.next().is_some() {
        return Err("KERNEL_BUILD_AMBIGUOUS");
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn bad_inventory_is_local_and_retried_without_touching_the_obstacle(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let kind = KernelKind::SingBox;
        for name in [".retired", "versions"] {
            let directory = tempfile::tempdir()?;
            let home = directory.path().join(kind.id());
            fs::create_dir(&home)?;
            let obstacle = home.join(name);
            fs::write(&obstacle, b"unrelated")?;
            let store = Installations::default();
            // The pin's independently established presence survives a failed scan.
            store.inspect((kind, None), || Ok(true)).await?;
            let inspect = || store.inspect_extension(kind, directory.path().to_path_buf());
            assert_eq!(inspect().await?, Some("KERNEL_STORE_UNAVAILABLE"));
            {
                let state = store.0.lock().map_err(|_poison| "busy")?;
                assert_eq!(state.present.get(&(kind, None)), Some(&Ok(true)));
                assert!(state.pending_updates(kind).is_none());
                drop(state);
            }
            assert_eq!(fs::read(&obstacle)?, b"unrelated");
            fs::remove_file(&obstacle)?;
            fs::create_dir_all(
                home.join("versions")
                    .join(format!("v1.14.11_{}", "f".repeat(64))),
            )?;
            assert_eq!(inspect().await?, None);
            let state = store.0.lock().map_err(|_poison| "busy")?;
            assert_eq!(state.pending_updates(kind).ok_or("unread")?.len(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn fresh_store_can_clean_an_old_tag_but_never_trusts_its_label(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let kind = KernelKind::SingBox;
        let tag = "v1.14.11";
        let digest = "f".repeat(64);
        let parent = root.path().join(kind.id()).join("versions");
        let path = parent.join(format!("{tag}_{digest}"));
        fs::create_dir_all(&path)?;
        fs::write(root.path().join("installed.json"), b"untrusted")?;
        let store = Installations::default();
        store.recover(kind, root.path()).await?;
        {
            let state = store.0.lock().map_err(|_poison| "busy")?;
            assert!(state.updates.is_empty());
            assert!(state.present.is_empty());
            let pending = state.pending_updates(kind).ok_or("unread")?;
            drop(state);
            let [old] = pending.as_slice() else {
                return Err("missing".into());
            };
            assert_eq!(old.latest_tag, tag);
            assert!(!old.cleanup_only);
        }
        assert!(select(root.path(), kind, tag, None, Some(true)).is_err());
        assert!(select(root.path(), kind, "../versions", None, None).is_err());
        let other = parent.join(format!("{tag}_{}", "a".repeat(64)));
        fs::create_dir(&other)?;
        assert_eq!(
            select(root.path(), kind, tag, None, None),
            Err("KERNEL_BUILD_AMBIGUOUS")
        );
        select(root.path(), kind, tag, Some(&digest), Some(false))?
            .uninstall(root.path())?
            .cleanup()?;
        assert!(!path.exists());
        assert!(other.exists());
        Ok(())
    }
}

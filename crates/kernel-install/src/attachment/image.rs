//! Recovery of a locally approved native attachment. This format is private to
//! the recovery store. Neither backup import nor IPC can construct this type.
use super::{NativeAttachment, NativeConfig};
use crate::{
    check_native_privileges, invalid,
    probe::{MAX_DEPENDENCIES, MAX_TOTAL},
    recovery::{
        codec::{launch, put, take, CONTEXT, DOCUMENT},
        SealedSnapshot, Store,
    },
    CheckedConfig, VerifiedBuild,
};
use std::{collections::BTreeMap, io};

const MAGIC: &[u8] = b"zephyr/native/v1\0";
impl NativeAttachment {
    /// Host context binds the profile and the conditional settings changes.
    /// Use only the selected bytes, even if the originals have since moved.
    pub fn seal_native(
        &self,
        checked: &CheckedConfig,
        key: &[u8; 32],
        id: [u8; 16],
        context: &[u8],
    ) -> io::Result<SealedSnapshot> {
        check_native_privileges()?;
        let build = checked.checked_native(&self.source, &self.files)?;
        let bytes = self.encode(&launch(build)?, context)?;
        SealedSnapshot::seal(key, id, bytes)?.pin(build)
    }

    fn encode(&self, build: &[u8], context: &[u8]) -> io::Result<Vec<u8>> {
        if [build, context]
            .iter()
            .any(|part| part.is_empty() || part.len() > CONTEXT)
        {
            return Err(invalid());
        }
        let mut bytes = MAGIC.to_vec();
        put(&mut bytes, build)?;
        put(&mut bytes, context)?;
        put(&mut bytes, &self.source)?;
        for (name, data) in &self.files {
            put(&mut bytes, name.as_bytes())?;
            put(&mut bytes, data)?;
        }
        Ok(bytes)
    }
}

/// No exec authority until a fresh ordinary-privilege probe and self-check.
pub struct NativeImage {
    build: Vec<u8>,
    context: Vec<u8>,
    attachment: NativeAttachment,
}

impl NativeImage {
    pub fn open(store: &Store, key: &[u8; 32], id: [u8; 16]) -> io::Result<Self> {
        check_native_privileges()?;
        Self::decode(&store.read_snapshot(key, id)?)
    }

    pub(crate) fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut input = bytes.strip_prefix(MAGIC).ok_or_else(invalid)?;
        let build = take(&mut input, CONTEXT)?.to_vec();
        let context = take(&mut input, CONTEXT)?.to_vec();
        let document = take(&mut input, DOCUMENT)?;
        let view = NativeConfig::inspect(document).map_err(|_reason| invalid())?;
        if view.dependencies().len() > MAX_DEPENDENCIES {
            return Err(invalid());
        }
        let mut files = BTreeMap::new();
        let mut remaining = usize::try_from(MAX_TOTAL).map_err(|_size| invalid())?;
        for expected in view.dependencies() {
            if take(&mut input, expected.len())? != expected.as_bytes() {
                return Err(invalid());
            }
            let file = take(&mut input, remaining)?;
            remaining -= file.len();
            files.insert(expected.clone(), file.to_vec());
        }
        if !input.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            build,
            context,
            attachment: NativeAttachment {
                source: document.to_vec(),
                files,
            },
        })
    }

    #[must_use]
    pub fn context(&self) -> &[u8] {
        &self.context
    }

    pub fn recheck(
        self,
        build: VerifiedBuild,
        active: &dyn Fn() -> bool,
    ) -> io::Result<(NativeAttachment, CheckedConfig)> {
        if self.build != launch(&build)? {
            return Err(invalid());
        }
        let checked = self
            .attachment
            .check(build, active)
            .map_err(|_issue| invalid())?;
        Ok((self.attachment, checked))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_exact_bytes_and_reinspects_the_authorized_set() -> io::Result<()> {
        let mut attachment = NativeAttachment {
            source: b"{ // keep\r\n\"route\":{\"rule_set\":[{\"type\":\"local\",\"path\":\"a.srs\"}]},\r\n}".to_vec(),
            files: BTreeMap::from([("a.srs".to_owned(), vec![0, 255, 8])]),
        };
        let encode = |a: &NativeAttachment| a.encode(b"pinned", b"context");
        let mut bytes = encode(&attachment)?;
        #[cfg(feature = "singbox")]
        assert!(matches!(
            crate::recovery::ExtensionImage::decode(&bytes)?,
            crate::recovery::ExtensionImage::Native(_)
        ));
        let image = NativeImage::decode(&bytes)?;
        assert_eq!(image.context(), b"context");
        assert!(image.attachment.source == attachment.source);
        assert!(image.attachment.files == attachment.files);
        for end in 0..bytes.len() {
            assert!(NativeImage::decode(bytes.get(..end).ok_or_else(invalid)?).is_err());
        }
        bytes.push(1);
        assert!(NativeImage::decode(&bytes).is_err());
        attachment.files.clear();
        assert!(NativeImage::decode(&encode(&attachment)?).is_err());
        attachment.files.insert("b.srs".to_owned(), vec![0, 255, 8]);
        assert!(NativeImage::decode(&encode(&attachment)?).is_err());
        attachment.source =
            br#"{"experimental":{"clash_api":{"external_controller":"0.0.0.0:99"}}}"#.to_vec();
        attachment.files.clear();
        assert!(NativeImage::decode(&encode(&attachment)?).is_err());
        Ok(())
    }
}

//! Length-delimited fields inside authenticated recovery images.
use crate::{invalid, VerifiedBuild};
use std::{collections::BTreeMap, io};

pub(crate) const CONTEXT: usize = 1024 * 1024;
pub(crate) const DOCUMENT: usize = 16 * 1024 * 1024;

/// Compare the saved description with a *separately* trusted build. The
/// recorded strings are never passed to a path lookup or a command builder.
pub(crate) fn launch(build: &VerifiedBuild) -> io::Result<Vec<u8>> {
    let spec = build
        .identity()
        .kind
        .extension_probe()
        .ok_or_else(invalid)?;
    let pins: BTreeMap<_, _> = build
        .plan
        .files
        .iter()
        .map(|(name, pin)| (name, pin.as_str()))
        .collect();
    serde_json::to_vec(&(
        build.identity(),
        pins,
        build.plan.install_name,
        spec.filename,
        spec.check_args,
        spec.run_args,
    ))
    .map_err(|_encoding| invalid())
}

pub(crate) fn put(out: &mut Vec<u8>, field: &[u8]) -> io::Result<()> {
    let len = u32::try_from(field.len()).map_err(|_length| invalid())?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(field);
    Ok(())
}

pub(crate) fn take<'a>(input: &mut &'a [u8], limit: usize) -> io::Result<&'a [u8]> {
    let (length, rest) = input.split_first_chunk::<4>().ok_or_else(invalid)?;
    let len = u32::from_be_bytes(*length) as usize;
    if len == 0 || len > limit {
        return Err(invalid());
    }
    let (field, remaining) = rest.split_at_checked(len).ok_or_else(invalid)?;
    *input = remaining;
    Ok(field)
}

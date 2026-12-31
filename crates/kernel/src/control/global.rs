/// A proposed change requires another authenticated read after selection.
/// Only a confirmed path may be used to activate global mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalRoute {
    Select,
    Confirmed,
}

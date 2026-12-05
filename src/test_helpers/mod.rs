pub(crate) mod deciders;
pub(crate) mod occ_replay;
#[cfg(feature = "redis")]
pub(crate) mod redis;
pub(crate) mod repository;

pub(crate) trait ValueType<T> {
    fn value(&self) -> T;
}

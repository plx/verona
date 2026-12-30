//! By-value methods outrank inherent methods taking &self (#1059).

pub(crate) trait Extension {
    fn integer(self) -> u64;
    fn float(self) -> f64;
}

impl<T> Extension for T {
    fn integer(self) -> u64 {
        42
    }
    fn float(self) -> f64 {
        42.5
    }
}

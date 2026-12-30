use crate::Durations;

/// What a device has counted since it was added, or has, as a Prometheus metric:
/// its name, labels and value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Count {
    pub name: &'static str,
    pub labels: Vec<(&'static str, String)>,
    pub value: Value,
}

/// A [`Count`]'s value; all of a name are of a kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Total(u64),
    /// What there is now.
    Level(u64),
    Durations(Box<Durations>),
}

impl Value {
    /// Adds another of the same kind.
    pub fn add(&mut self, other: &Self) {
        match (self, other) {
            (Self::Total(all), Self::Total(n)) | (Self::Level(all), Self::Level(n)) => *all += n,
            (Self::Durations(all), Self::Durations(d)) => {
                **all = [std::mem::take(&mut **all), (**d).clone()]
                    .into_iter()
                    .sum();
            }
            _ => {}
        }
    }
}

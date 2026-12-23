use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

/// In-flight limits for this replica only. An entry disappears with its last request, so the total
/// limit also bounds how many callers are remembered.
pub(crate) struct CallerAdmission {
    max_total: usize,
    in_flight: Mutex<InFlight>,
}

#[derive(Default)]
struct InFlight {
    total: usize,
    by_partition: HashMap<Arc<str>, usize>,
}

/// Why a request was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    CallerBusy,
    ServerBusy,
}

/// An admitted request's place, given back on drop.
pub(crate) struct Lease {
    admission: Arc<CallerAdmission>,
    partition: Arc<str>,
}

impl CallerAdmission {
    pub(crate) fn new(max_total: usize) -> Self {
        Self {
            max_total,
            in_flight: Mutex::default(),
        }
    }

    pub(crate) fn try_acquire(
        self: &Arc<Self>,
        partition: &Arc<str>,
        caller_limit: usize,
    ) -> Result<Lease, Refusal> {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let count = in_flight.by_partition.get(partition).copied().unwrap_or(0);
        if count >= caller_limit {
            return Err(Refusal::CallerBusy);
        }
        if in_flight.total >= self.max_total {
            return Err(Refusal::ServerBusy);
        }
        in_flight.total += 1;
        in_flight
            .by_partition
            .insert(Arc::clone(partition), count + 1);
        Ok(Lease {
            admission: Arc::clone(self),
            partition: Arc::clone(partition),
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut in_flight = self
            .admission
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        in_flight.total -= 1;
        if let Some(count) = in_flight.by_partition.get_mut(&self.partition) {
            *count -= 1;
            if *count == 0 {
                in_flight.by_partition.remove(&self.partition);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callers_have_their_own_limits_within_the_total() {
        let admission = Arc::new(CallerAdmission::new(3));
        let (a, b): (Arc<str>, Arc<str>) = ("a".into(), "b".into());
        let first = admission.try_acquire(&a, 2).ok().unwrap();
        let _second = admission.try_acquire(&a, 2).ok().unwrap();
        assert_eq!(
            admission.try_acquire(&a, 2).err(),
            Some(Refusal::CallerBusy)
        );
        let _third = admission.try_acquire(&b, 2).ok().unwrap();
        assert_eq!(
            admission.try_acquire(&b, 2).err(),
            Some(Refusal::ServerBusy)
        );
        drop(first);
        assert!(admission.try_acquire(&b, 2).is_ok());
        assert_eq!(admission.in_flight.lock().unwrap().by_partition.len(), 2);
    }
}

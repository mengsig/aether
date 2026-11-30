use ioprio::{BePriorityLevel, Class, Pid, Priority, Target, get_priority, set_priority};

const CURRENT_THREAD: Target = Target::Process(Pid::from_raw(0));

pub(super) struct LowerIoPriority(Priority);

impl LowerIoPriority {
    pub(super) fn apply() -> Option<Self> {
        let previous = match get_priority(CURRENT_THREAD) {
            Ok(previous) => previous,
            Err(error) => {
                tracing::warn!(%error, "cannot read I/O priority for migration backup");
                return None;
            }
        };
        let lowest = Class::BestEffort(BePriorityLevel::lowest());
        if matches!(previous.class(), Some(Class::Idle | Class::Realtime(_)))
            || previous.class() == Some(lowest)
        {
            return None;
        }
        match set_priority(CURRENT_THREAD, Priority::new(lowest)) {
            Ok(()) => Some(Self(previous)),
            Err(error) => {
                tracing::warn!(%error, "cannot lower I/O priority for migration backup");
                None
            }
        }
    }
}

impl Drop for LowerIoPriority {
    fn drop(&mut self) {
        if let Err(error) = set_priority(CURRENT_THREAD, self.0) {
            tracing::warn!(%error, "cannot restore I/O priority after migration backup");
        }
    }
}

use std::time::Duration;

use nara::save::prelude::SaveSlotStatus;

const INPUT_DEADLINE: Duration = Duration::from_secs(5);

pub(super) fn blocks_input(
    elapsed: Duration,
    opening: bool,
    statuses: [Option<&SaveSlotStatus>; 2],
) -> bool {
    elapsed < INPUT_DEADLINE && (opening || statuses.contains(&Some(&SaveSlotStatus::Loading)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_deadline_releases_input_while_the_managed_read_continues() {
        let loading = [Some(&SaveSlotStatus::Loading), Some(&SaveSlotStatus::Ready)];
        let before = INPUT_DEADLINE - Duration::from_millis(1);
        assert!(blocks_input(before, false, loading));
        assert!(blocks_input(before, true, [None, loading[1]]));
        assert!(!blocks_input(INPUT_DEADLINE, true, [None, loading[1]]));
        assert!(!blocks_input(INPUT_DEADLINE, false, loading));
        assert!(!blocks_input(before, false, [loading[1]; 2]));
    }
}

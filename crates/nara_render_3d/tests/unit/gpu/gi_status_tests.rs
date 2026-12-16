use super::*;
#[test]
fn issues_are_emitted_once_until_the_view_recovers() {
    let mut status = Gi3dViewStatus::default();
    for _ in 0..2 {
        status.degrade(Gi3dIssue::DdgiHistoryBudget);
        status.degrade(Gi3dIssue::InvalidAmbientCubeGrid);
    }
    assert_eq!(new_issues(None, &status).count(), 2);
    assert_eq!(new_issues(Some(&status), &status).count(), 0);
    assert_eq!(
        new_issues(Some(&Gi3dViewStatus::default()), &status).count(),
        2
    );
}

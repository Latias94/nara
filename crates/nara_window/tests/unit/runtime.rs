use super::*;

#[test]
fn cloned_backend_handles_share_one_authority_registry() {
    let handles = backend::BackendWindowHandles::default();
    let clone = handles.clone();
    let independent = backend::BackendWindowHandles::default();

    assert!(handles.shares_authority_with(&clone));
    assert!(!handles.shares_authority_with(&independent));
}

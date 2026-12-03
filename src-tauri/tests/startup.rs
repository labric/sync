#[test]
fn registers_startup_state_without_panicking() {
    drop(labric_sync_lib::app_builder());
}

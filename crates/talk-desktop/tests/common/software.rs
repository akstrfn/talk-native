use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
#[allow(clippy::needless_update)]
pub fn init(mock_time: bool) {
    let platform = TestingBackend::new(TestingBackendOptions {
        threading: true,
        mock_time,
        renderer_name: Some("software".into()),
        ..Default::default()
    });
    slint::platform::set_platform(Box::new(platform)).expect("one backend per integration binary");
}

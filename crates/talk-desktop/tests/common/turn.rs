pub async fn event_loop_turn() {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    slint::invoke_from_event_loop(move || {
        let _ = sender.send(());
    })
    .expect("testing event loop proxy");
    receiver.await.expect("event loop still running");
}

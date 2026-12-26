//! The server without own functions. Projects with extensions have their own
//! `main` that registers them; see `examples/shop`.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    finestatemachine::Fsm::new().run().await
}

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "yunqiagent-local",
    version,
    about = "YunqiAgent 本地 SQLite 陪伴入口"
)]
struct Cli {
    #[command(flatten)]
    local: yq_local::LocalArgs,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    yq_local::run(Cli::parse().local).await
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    autoops_sentinel::cli::main().await
}

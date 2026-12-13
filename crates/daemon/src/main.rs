#[tokio::main]
async fn main() {
    std::process::exit(idlehands::cli::run(std::env::args().collect()).await);
}

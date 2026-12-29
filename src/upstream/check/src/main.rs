fn main() -> anyhow::Result<()> {
    yr_upstream_check::check(std::env::args().any(|s| s == "--regenerate"))
}

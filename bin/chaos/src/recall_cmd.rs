#[derive(Debug, usage_rs::Args)]
pub struct RecallCommand {
    #[usage(subcommand)]
    sub: RecallSubcommand,
}

#[derive(Debug, usage_rs::Subcommands)]
enum RecallSubcommand {
    /// Download and verify the pinned model for later offline use.
    Prefetch {
        /// Verify an existing cache without making any network requests.
        #[usage(long)]
        offline: bool,
    },
}

pub async fn run(command: RecallCommand) -> anyhow::Result<()> {
    let RecallSubcommand::Prefetch { offline } = command.sub;
    let home = chaos_pwd::find_chaos_home()?;
    let snapshot = chaos_kern::recall_admin::prefetch(&home, offline).await?;
    println!("Recall model verified at {}", snapshot.display());
    Ok(())
}

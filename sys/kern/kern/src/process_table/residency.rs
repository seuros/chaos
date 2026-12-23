use super::*;

impl ProcessTable {
    pub async fn unload_idle_process(&self, id: ProcessId) -> ChaosResult<Option<Config>> {
        let process = self.get_process(id).await?;
        let config = process.chaos.session.config_for_reload().await;
        if config.ephemeral
            || !self.process_tree_is_quiescent(id).await?
            || !RolloutRecorder::journal_contains_process(&config.storage_home, id).await?
        {
            return Ok(None);
        }
        let tree = self.process_tree(id).await?;
        for (_, process) in &tree {
            if process
                .chaos
                .session
                .services
                .exec_manager
                .has_live_processes()
                .await
            {
                return Ok(None);
            }
        }
        process.shutdown_and_wait().await?;
        self.shutdown_descendants_and_wait(id).await?;
        self.state.processes.write().await.remove(&id);
        let mut histories = self.state.closed_process_histories.write().await;
        for (id, _) in &tree {
            histories.remove(id);
        }
        Ok(Some(config))
    }

    pub async fn reload_process(
        &self,
        config: Config,
        id: ProcessId,
        models: Arc<ModelsManager>,
    ) -> ChaosResult<Arc<Process>> {
        let history =
            RolloutRecorder::get_rollout_history_for_process(&config.storage_home, id).await?;
        let reloaded = Box::pin(self.state.spawn_process_with_source(
            config,
            history,
            self.state.auth_manager.clone(),
            self.agent_control(),
            self.session_source(),
            Vec::new(),
            false,
            None,
            None,
            None,
            models,
        ))
        .await?;
        Ok(reloaded.process)
    }
}

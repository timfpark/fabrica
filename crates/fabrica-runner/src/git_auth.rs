use fabrica_core::secret::SecretString;
use fabrica_git::worktree::GitTokenProvider;
use fabrica_github::app::AgentAppTokenProvider;
use std::sync::Arc;

/// Wraps an auto-refreshing [`AgentAppTokenProvider`] as a synchronous [`GitTokenProvider`]
/// resolved dynamically before each remote Git fetch operation.
pub fn build_app_git_token_provider(provider: Arc<AgentAppTokenProvider>) -> GitTokenProvider {
    Arc::new(move || {
        let provider = Arc::clone(&provider);
        let res: Result<SecretString, String> = match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| handle.block_on(provider.current_token()))
                    .map_err(|e| e.to_string())
            }
            _ => std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("failed to create tokio runtime for git auth: {e}"))?;
                rt.block_on(provider.current_token())
                    .map_err(|e| e.to_string())
            })
            .join()
            .map_err(|_| "git auth token thread panicked".to_string())?,
        };
        res.map(Some)
    })
}

/// Wraps a static `GH_TOKEN` as a [`GitTokenProvider`].
pub fn build_static_git_token_provider(token: SecretString) -> GitTokenProvider {
    Arc::new(move || Ok(Some(token.clone())))
}

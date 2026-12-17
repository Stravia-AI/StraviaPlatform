use async_trait::async_trait;

use crate::error::ResourceBlocker;

/// Core extension seam invoked around Project deletion.
///
/// Hosts can inspect external resources bound to a Project before deletion
/// (returning blockers to reject deletion with HTTP 409) and clean up
/// project-scoped extension records after the Project row is removed.
#[async_trait]
pub trait ProjectLifecycleHook: Send + Sync {
    async fn before_delete_project(&self, project_id: &str)
    -> anyhow::Result<Vec<ResourceBlocker>>;

    async fn on_project_deleted(&self, project_id: &str) -> anyhow::Result<()>;
}

/// Default project lifecycle hook imposing no extra blockers
/// and performing no extra post-delete cleanup.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopProjectLifecycleHook;

#[async_trait]
impl ProjectLifecycleHook for NoopProjectLifecycleHook {
    async fn before_delete_project(
        &self,
        _project_id: &str,
    ) -> anyhow::Result<Vec<ResourceBlocker>> {
        Ok(Vec::new())
    }

    async fn on_project_deleted(&self, _project_id: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

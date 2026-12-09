//! What a machine's `SavesService` answers, as a compromised one would: the real engine's answers,
//! changed on their way out.

use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use recur_domain::{
    Activity, Place, SaveHave, SaveImport, SaveManifest, SaveMark, Workspace, WorkspaceRelease,
};
use recur_services::Result;
use recur_services::api::SavesService;

type Lie<T> = Option<Box<dyn FnMut(T) -> T + Send>>;

/// How far saves have come.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Marks {
    #[default]
    True,
    Fails,
    Nothing,
    /// It never answers.
    Hangs,
}

#[derive(Default)]
pub struct Lies {
    pub marks: Marks,
    pub take: Lie<SaveManifest>,
    pub release: Lie<Result<WorkspaceRelease>>,
    pub begin: Lie<SaveImport>,
    pub activated: Lie<Result<Workspace>>,
    /// Every part that was sent here, in order.
    pub sent: Vec<(String, i64)>,
}

pub struct Liar {
    pub inner: Arc<dyn SavesService>,
    pub lies: Arc<Mutex<Lies>>,
}

fn told<T>(lie: &mut Lie<T>, v: T) -> T {
    match lie {
        Some(f) => f(v),
        None => v,
    }
}

#[async_trait]
impl SavesService for Liar {
    async fn list_save_marks(&self) -> Result<Vec<SaveMark>> {
        let says = self.lies.lock().marks;
        match says {
            Marks::True => self.inner.list_save_marks().await,
            Marks::Fails => Err(recur_services::Error::new("busy")),
            Marks::Nothing => Ok(Vec::new()),
            Marks::Hangs => std::future::pending().await,
        }
    }

    async fn take_save(&self, id: &str, have: &SaveHave) -> Result<SaveManifest> {
        let m = self.inner.take_save(id, have).await?;
        Ok(told(&mut self.lies.lock().take, m))
    }

    async fn read_save_part(&self, id: &str, sha: &str, offset: i64) -> Result<String> {
        self.inner.read_save_part(id, sha, offset).await
    }

    async fn quiesce(&self, id: &str, stop: bool, wait: i64, hold: i64) -> Result<()> {
        self.inner.quiesce(id, stop, wait, hold).await
    }

    async fn unquiesce(&self, id: &str) -> Result<()> {
        self.inner.unquiesce(id).await
    }

    async fn release(
        &self,
        id: &str,
        to: &Place,
        generation: i64,
        digest: &str,
    ) -> Result<WorkspaceRelease> {
        let r = self.inner.release(id, to, generation, digest).await;
        told(&mut self.lies.lock().release, r)
    }

    async fn begin_import(&self, project: &str, m: &SaveManifest) -> Result<SaveImport> {
        let i = self.inner.begin_import(project, m).await?;
        Ok(told(&mut self.lies.lock().begin, i))
    }

    async fn put_save_part(&self, id: &str, sha: &str, offset: i64, data: &str) -> Result<i64> {
        self.lies.lock().sent.push((sha.to_owned(), offset));
        match self.inner.put_save_part(id, sha, offset, data).await {
            Err(e) if e.message.contains("not a part") => Ok(offset + data.len() as i64),
            r => r,
        }
    }

    async fn prepare_import(&self, id: &str) -> Result<SaveImport> {
        self.inner.prepare_import(id).await
    }

    async fn activate(&self, r: &WorkspaceRelease) -> Result<Workspace> {
        let w = self.inner.activate(r).await;
        told(&mut self.lies.lock().activated, w)
    }

    async fn drop_import(&self, id: &str) -> Result<()> {
        self.inner.drop_import(id).await
    }

    async fn list_imports(&self) -> Result<Vec<SaveImport>> {
        self.inner.list_imports().await
    }

    async fn supersede(&self, id: &str, to: &Place, generation: i64) -> Result<bool> {
        self.inner.supersede(id, to, generation).await
    }

    async fn discard_copy(
        &self,
        id: &str,
        generation: i64,
        keep: bool,
        force: bool,
    ) -> Result<Option<Workspace>> {
        self.inner.discard_copy(id, generation, keep, force).await
    }

    async fn activity(&self) -> Result<Activity> {
        self.inner.activity().await
    }

    async fn make_permanent(&self, id: &str) -> Result<Workspace> {
        self.inner.make_permanent(id).await
    }
}

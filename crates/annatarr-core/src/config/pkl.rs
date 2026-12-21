use pklr::{Error, EvalCapabilities, Evaluator, Result};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

struct LocalModules(PathBuf);

fn denied() -> Error {
    Error::Eval("access denied by configuration policy".into())
}

impl EvalCapabilities for LocalModules {
    fn canonicalize(&mut self, path: &Path) -> Result<PathBuf> {
        let resolved = path.canonicalize().map_err(|e| Error::Io(path.into(), e))?;
        if !resolved.starts_with(&self.0) {
            return Err(denied());
        }
        Ok(resolved)
    }
    fn path_exists(&mut self, path: &Path) -> Result<bool> {
        Ok(self.canonicalize(path).is_ok())
    }
    fn is_file(&mut self, path: &Path) -> Result<bool> {
        Ok(self.canonicalize(path).is_ok_and(|p| p.is_file()))
    }
    fn read_to_string(&mut self, path: &Path) -> Result<String> {
        let path = self.canonicalize(path)?;
        std::fs::read_to_string(&path).map_err(|e| Error::Io(path, e))
    }
    fn read_bytes(&mut self, _: &Path) -> Result<Vec<u8>> {
        Err(denied())
    }
    fn create_dir_all(&mut self, _: &Path) -> Result<()> {
        Err(denied())
    }
    fn write_atomic(&mut self, _: &Path, _: &[u8]) -> Result<()> {
        Err(denied())
    }
    fn remove_file(&mut self, _: &Path) -> Result<()> {
        Err(denied())
    }
    fn read_env(&mut self, _: &str) -> Result<Option<String>> {
        Err(denied())
    }
    fn fetch_text(&mut self, _: &str) -> Result<String> {
        Err(denied())
    }
    fn fetch_bytes(&mut self, _: &str) -> Result<Vec<u8>> {
        Err(denied())
    }
    fn temp_dir(&mut self, _: &str) -> Result<PathBuf> {
        Err(denied())
    }
}

pub(super) fn evaluate(path: &Path, root: &Path) -> Result<serde_json::Value> {
    let mut evaluator = Evaluator::with_capabilities(LocalModules(root.into()));
    evaluator.set_base_path(root);
    evaluator.set_offline(true);
    evaluator.set_allowed_modules(vec!["pkl:".into(), "file:".into()]);
    evaluator.set_allowed_resources(vec![]);
    let cancel = Arc::new(AtomicBool::new(false));
    evaluator.set_cancel_flag(cancel.clone());
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel::<()>();
        scope.spawn(move || {
            if matches!(
                wait.recv_timeout(Duration::from_secs(5)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        let result = evaluator.eval_file(path).map(|module| module.to_json());
        drop(done);
        result
    })
}

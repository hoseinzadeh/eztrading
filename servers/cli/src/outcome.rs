//! How commands went, for a run from the command line: whether anything failed, and the jobs
//! whose results are still to come.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

static FAILED: AtomicBool = AtomicBool::new(false);
/// Jobs srvman took on, and jobs it reported on. A report can beat the note that the job was
/// taken on, so both are kept.
static JOBS: Mutex<Option<(HashSet<u64>, HashSet<u64>)>> = Mutex::new(None);

pub fn fail() {
    FAILED.store(true, Ordering::SeqCst);
}

/// Marks a failure if a server's answer says the request did not work.
pub fn check(reply: &dyn std::any::Any) {
    use com::net::{CodeSrvRep, DataSrvRep, JobSrvRep, SrvManRep};
    let error = matches!(reply.downcast_ref(), Some(SrvManRep::Error(_) | SrvManRep::JobSrv(_, JobSrvRep::Error(_)) | SrvManRep::CodeSrv(_, CodeSrvRep::Error(_))))
        || matches!(reply.downcast_ref(), Some(JobSrvRep::Error(_)))
        || matches!(reply.downcast_ref(), Some(CodeSrvRep::Error(_)))
        || matches!(reply.downcast_ref(), Some(DataSrvRep::Error(_)));
    if error {
        fail();
    }
}

pub fn failed() -> bool {
    FAILED.load(Ordering::SeqCst)
}

fn jobs<T>(f: impl FnOnce(&mut (HashSet<u64>, HashSet<u64>)) -> T) -> T {
    f(JOBS.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(Default::default))
}

pub fn submitted(ids: &[u64]) {
    jobs(|(sent, _)| sent.extend(ids));
}

pub fn reported(id: u64) {
    jobs(|(_, back)| back.insert(id));
}

pub fn waiting() -> bool {
    jobs(|(sent, back)| !sent.is_subset(back))
}

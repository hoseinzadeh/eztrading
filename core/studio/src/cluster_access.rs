//! Who may see and control which bots on the cluster.
//!
//! The admin (the owner account, or anyone when sign-in is off) sees everything. Every
//! other account has a cluster user of its own and sees only that user's bots, plugins and
//! deployments. The cluster itself does not check this, so keep its ports private.

use crate::cluster::{Cluster, DeployRequest, Task};
use serde_json::{json, Value};

/// The email that marks the cluster user of a Studio account.
pub fn email_of(account: &str) -> String {
    format!("studio-{account}@studio.invalid")
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Viewer {
    Admin,
    /// A cluster user's id.
    User(u32),
}

#[derive(Debug, PartialEq)]
pub enum Refused {
    /// Not theirs: answered like a bot that does not exist.
    NoSuchBot,
    Cluster(String),
}

impl Viewer {
    pub fn is_admin(self) -> bool {
        self == Viewer::Admin
    }

    fn owns(self, user_id: Option<u64>) -> bool {
        match self {
            Viewer::Admin => true,
            Viewer::User(me) => user_id == Some(u64::from(me)),
        }
    }

    /// The cluster's status, cut down to what this viewer may see.
    pub fn status(self, mut full: Value) -> Value {
        full["admin"] = json!(self.is_admin());
        let Viewer::User(me) = self else { return full };
        full["me"] = json!(me);
        let keep = |v: &mut Value, field: &str| {
            if let Some(list) = v.as_array_mut() {
                list.retain(|x| self.owns(x[field].as_u64()));
            }
        };
        keep(&mut full["bots"], "user_id");
        keep(&mut full["plugins"], "owner_id");
        keep(&mut full["users"], "id");
        // The machines of the cluster and its address are the admin's business.
        for field in ["servers", "addr", "problems"] {
            if full.get(field).is_some() {
                full[field] = if field == "addr" { Value::Null } else { json!([]) };
            }
        }
        if full.get("error").is_some() {
            full["error"] = json!("the cluster can't be reached; ask the admin");
        }
        full
    }

    /// The recorded runs this viewer may see.
    pub fn runs(self, all: Vec<com::perf::Summary>) -> Vec<com::perf::Summary> {
        all.into_iter().filter(|r| self.owns(Some(u64::from(r.user_id)))).collect()
    }

    pub fn owns_run(self, user_id: u32) -> bool {
        self.owns(Some(u64::from(user_id)))
    }

    pub fn may_see_task(self, task: &Task) -> bool {
        self.owns(Some(u64::from(task.user)))
    }

    /// A deployment by someone else always runs as themselves, with AI calls stopped:
    /// the job servers' AI connections are paid for by the admin.
    pub fn restrict(self, mut request: DeployRequest) -> DeployRequest {
        if let Viewer::User(me) = self {
            request.user = me;
            request.ai_stopped = true;
        }
        request
    }

    /// Refuses unless the bot is this viewer's.
    pub fn check_bot(self, cluster: &Cluster, bot: u32) -> Result<(), Refused> {
        let Viewer::User(me) = self else { return Ok(()) };
        match cluster.bot_owner(bot).map_err(Refused::Cluster)? {
            Some(owner) if owner == me => Ok(()),
            _ => Err(Refused::NoSuchBot),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Value {
        json!({
            "configured": true, "connected": true, "addr": "127.0.0.1:2022",
            "servers": ["jobsrv-1 connected"], "problems": ["x"],
            "users": [{ "id": 1, "name": "Dev" }, { "id": 7, "name": "bob" }],
            "bots": [{ "id": 10, "user_id": 1 }, { "id": 11, "user_id": 7 }],
            "plugins": [{ "id": 3, "owner_id": 1 }, { "id": 4, "owner_id": 7 }],
        })
    }

    #[test]
    fn the_admin_sees_everything_and_others_only_their_own() {
        let all = Viewer::Admin.status(full());
        assert_eq!(all["bots"].as_array().unwrap().len(), 2);
        assert_eq!(all["admin"], true);

        let bob = Viewer::User(7).status(full());
        assert_eq!(bob["bots"], json!([{ "id": 11, "user_id": 7 }]));
        assert_eq!(bob["plugins"], json!([{ "id": 4, "owner_id": 7 }]));
        assert_eq!(bob["users"], json!([{ "id": 7, "name": "bob" }]));
        assert_eq!((&bob["servers"], &bob["addr"], &bob["problems"]), (&json!([]), &Value::Null, &json!([])));
        assert_eq!(bob["admin"], false);
    }

    #[test]
    fn performance_runs_are_listed_only_for_their_owner() {
        let run = |run, user_id| com::perf::Summary { run, user_id, ..Default::default() };
        let all = || vec![run(1, 1), run(2, 7), run(3, 7)];
        assert_eq!(Viewer::Admin.runs(all()).len(), 3);
        let bob: Vec<u32> = Viewer::User(7).runs(all()).iter().map(|r| r.run).collect();
        assert_eq!(bob, vec![2, 3]);
        assert!(Viewer::User(9).runs(all()).is_empty());
        assert!(Viewer::User(7).owns_run(7) && !Viewer::User(7).owns_run(1) && Viewer::Admin.owns_run(1));
    }

    #[test]
    fn others_deploy_only_as_themselves_with_ai_stopped() {
        let ask = || DeployRequest { user: 1, name: "x".into(), source: String::new(), machine: "M".into(), params: Default::default(), bar_seconds: None, ai_stopped: false, capital: None, broker: None, fresh: false, calendar: None, hours: None };
        let r = Viewer::User(7).restrict(ask());
        assert_eq!((r.user, r.ai_stopped), (7, true));
        let r = Viewer::Admin.restrict(ask());
        assert_eq!((r.user, r.ai_stopped), (1, false));
    }
}

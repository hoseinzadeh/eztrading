use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::{transaction, Store};
use crate::status::Status;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct User {
    id: u32,
    name: String,
    lastname: Option<String>,
    email: String,
    phonenumber: String,
    joined: String,
    plan: Plan,
}

impl User {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn new(
        name: String,
        lastname: Option<String>,
        email: String,
        phonenumber: String,
        plan: Option<Plan>,
    ) -> Self {
        Self {
            id: 0,
            name,
            lastname,
            email,
            phonenumber,
            joined: "".into(),
            plan: plan.unwrap_or_default(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn lastname(&self) -> Option<&str> {
        self.lastname.as_deref()
    }

    pub fn email(&self) -> &str {
        &self.email
    }

    pub fn phonenumber(&self) -> &str {
        &self.phonenumber
    }

    pub fn joined(&self) -> &str {
        &self.joined
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// A user as read from the database.
    pub fn stored(
        id: u32,
        name: String,
        lastname: Option<String>,
        email: String,
        phonenumber: String,
        joined: String,
        plan: Plan,
    ) -> Self {
        Self { id, name, lastname, email, phonenumber, joined, plan }
    }

    pub fn download_all(db: &mut dyn Store) -> Result<HashMap<u32, User>, Status> {
        Ok(db.users()?.into_iter().map(|user| (user.id, user)).collect())
    }

    /// Store a new user with their plan.
    pub fn upload(mut self, db: &mut dyn Store) -> Result<Self, Status> {
        self.id = transaction(db, |db| db.add_user(&self))?;
        Ok(self)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Plan {
    pub follow: u8,
    pub simulate: u8,
    pub develop: u8,
    pub earn: u8,
}

impl Default for Plan {
    fn default() -> Self {
        Self { follow: 1, simulate: 1, develop: 1, earn: 0 }
    }
}

#[cfg(test)]
mod test {

    #[test]
    fn transfer() {
        use super::*;
        let user = User::new(
            "name".into(),
            Some("lastname".into()),
            "email".into(),
            "phonenumber".into(),
            Some(Plan {
                follow: 1,
                simulate: 2,
                develop: 3,
                earn: 4,
            }),
        );
        let pack = serde_json::to_string(&user).unwrap();
        println!("{}", pack);
    }
}

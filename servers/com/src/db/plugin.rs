use crate::{
    data::Contents,
    failed,
    net::{PluginId, PluginName, UserId},
    status::{ErrorCode, Status},
};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::Store;

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct Plugin {
    pub id: u32,
    pub user_id: u32,
    pub name: String,
    pub source: String,
    pub lib: Option<Vec<u8>>,
    pub version: String,
    pub price: Option<f32>,
    pub machines: Option<Contents>,
    pub date: Option<NaiveDate>,
    pub published: bool,
}

impl Plugin {
    /// Store a new, unpublished plugin and return it with its id.
    pub fn new(
        db: &mut dyn Store,
        user_id: u32,
        name: String,
        source: String,
        version: String,
    ) -> Result<Self, Status> {
        let mut res = Self { user_id, name, source, version, ..Default::default() };
        res.id = db.add_plugin(&res)?;
        Ok(res)
    }

    pub fn download_all(db: &mut dyn Store) -> Result<HashMap<u32, Plugin>, Status> {
        Ok(db.plugins()?.into_iter().map(|p| (p.id, p)).collect())
    }

    pub fn by_id(db: &mut dyn Store, id: PluginId) -> Result<Plugin, Status> {
        db.plugin(id)?.ok_or_else(|| failed!(format!("No plugin with id {id}"), ErrorCode::Database))
    }

    pub fn by_user(db: &mut dyn Store, user: UserId, name: PluginName) -> Result<Plugin, Status> {
        db.plugin_by_name(user, &name)?
            .ok_or_else(|| failed!(format!("No plugin '{name}' for user {user}"), ErrorCode::Database))
    }

    /// Save the changes to a stored plugin.
    pub fn upload(self, db: &mut dyn Store) -> Result<Self, Status> {
        db.save_plugin(&self)?;
        Ok(self)
    }
}

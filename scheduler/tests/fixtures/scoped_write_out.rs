use std::collections::HashMap;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CountWords;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Counts {
    pub map: HashMap<String, u64>,
}
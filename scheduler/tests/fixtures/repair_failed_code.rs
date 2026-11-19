use serde::{Deserialize, Serialize};
pub struct CountWords;
impl CountWords {
    fn broken(&self) -> i32 { "not a number" }
}

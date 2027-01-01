use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::valid_id;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EditPlan(Vec<Edit>);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Edit {
    Crop { id: String, parameters: Crop },
    Rotate { id: String, parameters: Rotate },
    Mirror { id: String, parameters: Mirror },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rotate {
    angle: u16,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Mirror {
    axis: Axis,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Axis {
    Horizontal,
    Vertical,
}

pub enum Step {
    Rotate(u16),
    Mirror(Axis),
}

impl EditPlan {
    pub fn parse(rows: Vec<Value>) -> Option<Self> {
        if !(1..=4).contains(&rows.len()) {
            return None;
        }
        let plan = Self(serde_json::from_value(Value::Array(rows)).ok()?);
        plan.is_valid().then_some(plan)
    }

    pub fn is_valid(&self) -> bool {
        if !(1..=4).contains(&self.0.len()) {
            return false;
        }
        let mut ids = Vec::new();
        let mut kinds = [false; 4];
        for (index, edit) in self.0.iter().enumerate() {
            let (id, kind) = match edit {
                Edit::Crop { id, parameters }
                    if index == 0 && parameters.width > 0 && parameters.height > 0 =>
                {
                    (id, 0)
                }
                Edit::Rotate { id, parameters }
                    if matches!(parameters.angle, 0 | 90 | 180 | 270) =>
                {
                    (id, 1)
                }
                Edit::Mirror { id, parameters } => (
                    id,
                    match parameters.axis {
                        Axis::Horizontal => 2,
                        Axis::Vertical => 3,
                    },
                ),
                _ => return false,
            };
            if !valid_id(id) || ids.contains(&id) || std::mem::replace(&mut kinds[kind], true) {
                return false;
            }
            ids.push(id);
        }
        true
    }

    pub fn crop(&self) -> Option<Crop> {
        match self.0.first()? {
            Edit::Crop { parameters, .. } => Some(*parameters),
            _ => None,
        }
    }

    pub fn steps(&self) -> impl Iterator<Item = Step> + '_ {
        self.0.iter().filter_map(|edit| match edit {
            Edit::Crop { .. } => None,
            Edit::Rotate { parameters, .. } => Some(Step::Rotate(parameters.angle)),
            Edit::Mirror { parameters, .. } => Some(Step::Mirror(parameters.axis)),
        })
    }
}

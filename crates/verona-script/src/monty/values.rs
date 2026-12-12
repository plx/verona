//! Bound conversion between Monty's object graph and JSON tool data (#210).

use monty_pool::ResumeValue;
use monty_types::{CallArgs, MontyException, MontyObject, ObjectRef};
use serde_json::{Map, Value};

use super::{HostReply, Resource, Result, RuntimeError};

fn invalid() -> RuntimeError {
    RuntimeError::Script(
        "use JSON values with string keys, finite numbers and signed 64-bit integers".into(),
    )
}

// Native objects can have cycles and shared subgraphs. Never recursively
// expand them into unbounded trees on the trusted host.
pub(super) struct Budget(pub(super) usize);
impl Budget {
    pub(super) fn charge(&mut self, n: usize) -> Result<()> {
        self.0 = self
            .0
            .checked_sub(n)
            .ok_or(RuntimeError::Limit(Resource::Memory))?;
        Ok(())
    }

    fn depth(&mut self, level: u8) -> Result<()> {
        if level >= 48 {
            return Err(RuntimeError::Script(
                "use acyclic JSON values less than 48 levels deep".into(),
            ));
        }
        self.charge(size_of::<Value>())
    }

    pub(super) fn arguments(&mut self, args: &CallArgs) -> Result<Value> {
        if args.args().len() == 1
            && args.kwargs().len() == 0
            && let Some(object) = args.arg(0)
            && object.type_name() == "dict"
        {
            return self.decode(object, 0);
        }
        if args.args().len() != 0 {
            return Err(RuntimeError::Script(
                "pass keyword arguments or one dictionary, e.g. await read(path='a.txt')".into(),
            ));
        }
        self.dict(args.kwargs(), 0)
    }

    fn dict<'a>(
        &mut self,
        items: impl IntoIterator<Item = (ObjectRef<'a>, ObjectRef<'a>)>,
        level: u8,
    ) -> Result<Value> {
        let mut map = Map::new();
        for (key, value) in items {
            let name = key.as_str().ok_or_else(invalid)?;
            self.charge(name.len())?;
            map.insert(name.to_owned(), self.decode(value, level + 1)?);
        }
        Ok(Value::Object(map))
    }

    pub(super) fn decode(&mut self, value: ObjectRef<'_>, level: u8) -> Result<Value> {
        self.depth(level)?;
        match value.type_name() {
            "NoneType" => Ok(Value::Null),
            "bool" => Ok(Value::Bool(value.as_bool().ok_or_else(invalid)?)),
            "str" => {
                let text = value.as_str().ok_or_else(invalid)?;
                self.charge(text.len())?;
                Ok(Value::String(text.into()))
            }
            "int" => Ok(value.as_int().ok_or_else(invalid)?.into()),
            "float" => Ok(value
                .as_float()
                .filter(|n| n.is_finite())
                .ok_or_else(invalid)?
                .into()),
            "list" | "tuple" => {
                let mut out = Vec::new();
                for child in value.items().ok_or_else(invalid)? {
                    out.push(self.decode(child, level + 1)?);
                }
                Ok(Value::Array(out))
            }
            "dict" => self.dict(value.pairs().ok_or_else(invalid)?, level),
            _ => Err(invalid()),
        }
    }

    fn encode(&mut self, value: &Value, level: u8) -> Result<MontyObject> {
        self.depth(level)?;
        Ok(match value {
            Value::Null => MontyObject::none(),
            Value::Bool(v) => MontyObject::bool(*v),
            Value::String(s) => {
                self.charge(s.len())?;
                MontyObject::string(s)
            }
            Value::Number(n) if n.is_f64() => MontyObject::float(n.as_f64().ok_or_else(invalid)?),
            Value::Number(n) => MontyObject::int(n.as_i64().ok_or_else(invalid)?),
            Value::Array(values) => {
                let items = values
                    .iter()
                    .map(|v| self.encode(v, level + 1))
                    .collect::<Result<Vec<_>>>()?;
                MontyObject::list(items)
            }
            Value::Object(map) => {
                let mut items = Vec::new();
                for (key, value) in map {
                    self.charge(key.len())?;
                    items.push((MontyObject::string(key), self.encode(value, level + 1)?));
                }
                MontyObject::dict(items)
            }
        })
    }

    pub(super) fn reply(&mut self, reply: &HostReply) -> Result<ResumeValue> {
        Ok(match reply {
            HostReply::Value(value) => ResumeValue::Return(self.encode(value, 0)?),
            HostReply::Error(message) => {
                self.charge(message.len())?;
                ResumeValue::Error(MontyException::runtime_error(message))
            }
        })
    }
}

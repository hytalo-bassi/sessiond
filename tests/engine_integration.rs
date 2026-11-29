use std::collections::BTreeMap;
use theos_sessiond::engine::{Engine, MutationOptions};
use theos_sessiond::layer::ConfigMap;
use theos_sessiond::path::{ConfigPath, Namespace};
use theos_sessiond::registry::{ProgramId, SchemaOrigin};
use theos_sessiond::schema::{KeyDefinition, Schema, ValueKind};
use theos_sessiond::value::Value;

fn schema(namespace: &str, owner: &str, custom: bool) -> Schema {
    Schema {
        schema_version: 1,
        namespace: Namespace::parse(namespace).unwrap(),
        owner: ProgramId::parse(owner).unwrap(),
        custom,
        keys: BTreeMap::from([(
            "height".to_string(),
            KeyDefinition::new(ValueKind::Int, Value::Integer(32)),
        )]),
        renames: BTreeMap::new(),
    }
}

#[test]
fn end_to_end_mutation_lifecycle() {
    let mut engine = Engine::new();
    let owner = ProgramId::parse("org.theos.panel").unwrap();
    engine
        .register_schema(
            &owner,
            schema("config.panel", owner.as_str(), false),
            SchemaOrigin::System,
            true,
        )
        .unwrap();

    let user = ConfigMap::from_entries([(
        ConfigPath::parse("config.panel.height").unwrap(),
        Value::Integer(40),
    )]);
    engine.replace_user_layer(user).unwrap();

    let path = ConfigPath::parse("config.panel.height").unwrap();
    let changed = engine
        .set(path.clone(), Value::Integer(48), MutationOptions::default())
        .unwrap();
    assert_eq!(engine.get(&path), Some(&Value::Integer(48)));
    assert_eq!(changed.events.len(), 1);
    assert_eq!(changed.events[0].from_revision, 1);
    assert_eq!(changed.events[0].to_revision, 2);

    let reset = engine
        .reset(path.clone(), MutationOptions::default())
        .unwrap();
    assert_eq!(engine.get(&path), Some(&Value::Integer(40)));
    assert_eq!(
        reset.events[0].changes.get(&path),
        Some(&Value::Integer(40))
    );
    assert_eq!(reset.events[0].to_revision, 3);

    engine.set_program_presence(&owner, false);
    let still = engine
        .set(path.clone(), Value::Integer(48), MutationOptions::default())
        .unwrap();
    assert_eq!(still.revision, 4);
    assert_eq!(engine.get(&path), Some(&Value::Integer(48)));
}

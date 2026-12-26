use serde_json::{json, Value};
use std::{env, fs, path::PathBuf};

fn catalog_file(name: &str) -> Value {
    let path = format!("src/capabilities/{name}.json");
    println!("cargo:rerun-if-changed={path}");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

// An input group owns a set of fields and a required prefix. Never let
// a local definition silently replace a shared constraint (or vice versa).
fn include_inputs(schema: &mut Value, shared: &Value, id: &str) {
    if schema.is_string() {
        *schema = json!({"base": schema.take()});
    }
    let Some(name) = schema.as_object_mut().expect("schema object").remove("base") else {
        return;
    };
    let name = name.as_str().expect("input group name");
    let group = shared["inputs"][name].as_object()
        .unwrap_or_else(|| panic!("{id}: unknown input group {name}"));
    for (key, value) in group {
        match key.as_str() {
            "required" | "optional" => {
                let mut fields = value.clone();
                if let Some(extra) = schema.get_mut(key) {
                    fields.as_array_mut().unwrap().append(extra.as_array_mut().unwrap());
                }
                schema[key] = fields;
            }
            "properties" => {
                for (field, spec) in value.as_object().unwrap() {
                    assert!(schema["properties"].get(field).is_none(), "{id}: conflicting {field}");
                    schema["properties"][field] = spec.clone();
                }
            }
            "type" | "additionalProperties" | "anyOf" => {
                assert!(schema.get(key).is_none(), "{id}: conflicting {key}");
                schema[key] = value.clone();
            }
            _ => panic!("{id}: unsupported input group field {key}"),
        }
    }
}

// Only the input declarations are shared. The node still receives ordinary,
// closed JSON schemas and no reference resolver runs on a request path.
fn build_catalog() {
    let shared = catalog_file("shared");
    let mut catalog = Vec::new();
    for name in ["m0", "m1", "m2", "m3", "m4", "android"] {
        let mut file = catalog_file(name);
        for op in file.as_array_mut().expect("operation list") {
            let id = op["id"].as_str().expect("operation id").to_owned();
            if let Some(profile) = op.as_object_mut().unwrap().remove("profile") {
                let name = profile.as_str().expect("profile name");
                let profile = shared["profiles"][name]
                    .as_object()
                    .unwrap_or_else(|| panic!("{id}: unknown profile {name}"));
                for (key, value) in profile {
                    assert!(matches!(
                        key.as_str(),
                        "scope" | "tags" | "required_capabilities" | "keywords" | "result_format"
                    ));
                    assert!(op.get(key).is_none(), "{id}: conflicting {key}");
                    op[key] = value.clone();
                }
            }
            // The console's standard search aliases are its action name and
            // the first Chinese sentence. Custom keywords remain authoritative.
            if op.get("component").is_some() && op.get("keywords").is_none() {
                let action = id.strip_prefix("agent.claude.").expect("Claude operation");
                let description = op["description"].as_str().unwrap();
                op["keywords"] = json!([action.replace('_', " "), description.split('。').next().unwrap()]);
            }
            include_inputs(&mut op["schema"], &shared, &id);
            let schema = op["schema"].as_object_mut().expect("input schema");
            let optional = schema.remove("optional").unwrap_or_else(|| json!([]));
            let mut fields = schema.remove("properties").unwrap_or_else(|| json!({}));
            let required = schema["required"].as_array().expect("required parameters");
            let mut names = std::collections::BTreeSet::new();
            for field in required
                .iter()
                .chain(optional.as_array().expect("optional parameters"))
            {
                let key = field.as_str().expect("parameter name");
                assert!(names.insert(key), "{id}: repeated parameter {key}");
                if fields.get(key).is_none() {
                    let parameter = &shared["parameters"][key];
                    assert!(parameter.is_object(), "{id}: unknown parameter {key}");
                    fields[key] = parameter.clone();
                }
            }
            let definitions = fields.as_object_mut().expect("parameter definitions");
            for field in definitions.values_mut() {
                include_inputs(field, &shared, &id);
            }
            assert!(
                schema.keys().all(|k| matches!(k.as_str(), "required" | "anyOf")),
                "{id}: unexpected schema"
            );
            schema.insert("properties".into(), fields);
            schema.insert("type".into(), json!("object"));
            schema.insert("additionalProperties".into(), json!(false));
            catalog.push(op.take());
        }
    }
    let path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("catalog.json");
    fs::write(path, serde_json::to_vec(&catalog).unwrap()).unwrap();
}

// Keep exact path matching in the binary. Neither the URL nor a runtime
// change to the page should be able to add files to the serving list.
fn build_panel() {
    let names: Vec<String> = serde_json::from_str(include_str!("../wevia-panel.json")).unwrap();
    let mut routes = String::from("match path {\n");
    for name in names {
        let file = name.strip_prefix("vendor/").unwrap_or(&name);
        assert!(file.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)));
        let mime = match file.rsplit_once('.') {
            Some((_, "js")) => "application/javascript",
            Some((_, "css")) => "text/css",
            _ => panic!("unknown panel asset {name}"),
        };
        let url = format!("/{name}");
        routes.push_str(&format!("    {url:?} => Some(({name:?}, {mime:?})),\n"));
    }
    routes.push_str("    _ => None,\n}");
    let path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("panel.rs");
    fs::write(path, routes).unwrap();
}

fn main() {
    build_catalog();
    build_panel();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rerun-if-changed=src/system/windows_gpu.cpp");
        cc::Build::new()
            .cpp(true)
            .file("src/system/windows_gpu.cpp")
            .compile("wevia_windows_gpu");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/system/darwin_socket.c");
        cc::Build::new()
            .file("src/system/darwin_socket.c")
            .compile("wevia_darwin_socket");
    }
}

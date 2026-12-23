use serde_json::{json, Value};
use std::{env, fs, path::PathBuf};

fn catalog_file(name: &str) -> Value {
    let path = format!("src/capabilities/{name}.json");
    println!("cargo:rerun-if-changed={path}");
    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap_or_else(|e| panic!("{path}: {e}"))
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
                        "scope" | "tags" | "required_capabilities"
                    ));
                    assert!(op.get(key).is_none(), "{id}: conflicting {key}");
                    op[key] = value.clone();
                }
            }
            let schema = op["schema"].as_object_mut().expect("input schema");
            let optional = schema.remove("optional").unwrap_or_else(|| json!([]));
            let mut fields = schema.remove("properties").unwrap_or_else(|| json!({}));
            let required = schema["required"].as_array().expect("required parameters");
            for field in required
                .iter()
                .chain(optional.as_array().expect("optional parameters"))
            {
                let key = field.as_str().expect("parameter name");
                if fields.get(key).is_none() {
                    let parameter = &shared["parameters"][key];
                    assert!(parameter.is_object(), "{id}: unknown parameter {key}");
                    fields[key] = parameter.clone();
                }
            }
            assert!(
                fields.is_object()
                    && schema
                        .keys()
                        .all(|k| matches!(k.as_str(), "required" | "anyOf")),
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

fn main() {
    build_catalog();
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

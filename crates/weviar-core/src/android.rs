//! Android Context is the only handwritten JNI boundary.

use jni::objects::{GlobalRef, JClass, JObject};
use jni::JNIEnv;
use std::sync::Mutex;

static APPLICATION_CONTEXT: Mutex<Option<GlobalRef>> = Mutex::new(None);

fn initialize_context(env: &mut JNIEnv<'_>, context: JObject<'_>) -> Result<(), String> {
    let mut saved = APPLICATION_CONTEXT.lock().map_err(|e| e.to_string())?;
    if saved.is_some() {
        return Ok(());
    }
    let vm = env.get_java_vm().map_err(|e| e.to_string())?;
    let global = env.new_global_ref(context).map_err(|e| e.to_string())?;
    // The VM and the retained application Context outlive all native node calls.
    unsafe {
        ndk_context::initialize_android_context(
            vm.get_java_vm_pointer().cast(),
            global.as_obj().as_raw().cast(),
        );
    }
    *saved = Some(global);
    Ok(())
}

#[no_mangle]
pub extern "system" fn Java_org_weviar_android_NativeBootstrap_initialize(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    context: JObject<'_>,
) {
    if let Err(message) = initialize_context(&mut env, context) {
        let _ = env.throw_new("java/lang/IllegalStateException", message);
    }
}

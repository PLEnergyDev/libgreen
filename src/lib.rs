pub mod bundles;
pub mod measurements;
pub mod topology;

use measurements::MeasurementContext;

#[unsafe(no_mangle)]
pub extern "C" fn measure_start() -> *mut MeasurementContext {
    measurements::measure_start()
}

#[unsafe(no_mangle)]
pub extern "C" fn measure_stop(context: *mut MeasurementContext) {
    measurements::measure_stop(context)
}

#[cfg(all(target_os = "linux", any(target_arch = "x86", target_arch = "x86_64")))]
pub mod jni {
    use crate::measurements::MeasurementContext;
    use jni::objects::JClass;
    use jni::sys::jlong;
    use jni::JNIEnv;

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_Green_measureStart(_env: JNIEnv, _class: JClass) -> jlong {
        crate::measurements::measure_start() as jlong
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_Green_measureStop(_env: JNIEnv, _class: JClass, context: jlong) {
        crate::measurements::measure_stop(context as *mut MeasurementContext);
    }
}


use jni::{
    Env,
    errors::Result,
    jni_sig, jni_str,
    objects::{JObject, JValue},
};

/// Calls `f` with each element of a `java.util.List`, giving every element a local reference
/// frame of its own.
///
/// Dropping a local reference does not delete it, so a plain loop keeps every element (and
/// whatever is created while handling it) alive until the caller's frame is popped. The lists of a
/// GATT database are as long as the peripheral makes them, and Android releases before 8.0 abort
/// the process when a thread exceeds its local reference limit (512 on Android 7).
pub fn for_each_list_element(
    env: &mut Env<'_>,
    list: &JObject<'_>,
    mut f: impl for<'frame> FnMut(&mut Env<'frame>, JObject<'frame>) -> Result<()>,
) -> Result<()> {
    let size = env
        .call_method(list, jni_str!("size"), jni_sig!("()I"), &[])?
        .i()?;
    for i in 0..size {
        env.with_local_frame(8, |env| {
            let element = env
                .call_method(
                    list,
                    jni_str!("get"),
                    jni_sig!("(I)Ljava/lang/Object;"),
                    &[JValue::from(i)],
                )?
                .l()?;
            f(env, element)
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::super::test_utils;
    use super::for_each_list_element;
    use jni::{
        Env,
        errors::{Error, Result},
        jni_sig, jni_str,
        objects::JObject,
    };

    // AtomicInteger rather than Integer, so that every element is an object of its own that the
    // garbage collector can free (Integer.valueOf() hands out cached instances).
    fn integer_list<'local>(env: &mut Env<'local>, values: &[i32]) -> Result<JObject<'local>> {
        let list = env.new_object(jni_str!("java/util/ArrayList"), jni_sig!("()V"), &[])?;
        for value in values {
            env.with_local_frame(1, |env| -> Result<()> {
                let element = env.new_object(
                    jni_str!("java/util/concurrent/atomic/AtomicInteger"),
                    jni_sig!("(I)V"),
                    &[(*value).into()],
                )?;
                env.call_method(
                    &list,
                    jni_str!("add"),
                    jni_sig!("(Ljava/lang/Object;)Z"),
                    &[(&element).into()],
                )?;
                Ok(())
            })?;
        }
        Ok(list)
    }

    #[test]
    fn test_for_each_list_element() {
        test_utils::with_env(|env| {
            let list = integer_list(env, &[1, 2, 3])?;
            let mut seen = Vec::new();
            for_each_list_element(env, &list, |env, element| {
                let value = env
                    .call_method(&element, jni_str!("intValue"), jni_sig!("()I"), &[])?
                    .i()?;
                seen.push(value);
                Ok(())
            })?;
            assert_eq!(seen, [1, 2, 3]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn test_for_each_list_element_stops_at_error() {
        test_utils::with_env(|env| {
            let list = integer_list(env, &[1, 2, 3])?;
            let mut calls = 0;
            let result = for_each_list_element(env, &list, |_env, _element| {
                calls += 1;
                Err(Error::WrongObjectType)
            });
            assert!(matches!(result, Err(Error::WrongObjectType)));
            assert_eq!(calls, 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn test_for_each_list_element_releases_local_refs() {
        test_utils::with_env(|env| {
            let list = integer_list(env, &[1, 2, 3])?;
            let mut elements = Vec::new();
            for_each_list_element(env, &list, |env, element| {
                elements.push(env.new_weak_ref(&element)?);
                Ok(())
            })?;
            assert_eq!(elements.len(), 3);

            // Only a local reference left behind by the iteration could keep an element alive
            // once the list has let go of it.
            env.call_method(&list, jni_str!("clear"), jni_sig!("()V"), &[])?;
            env.call_static_method(
                jni_str!("java/lang/System"),
                jni_str!("gc"),
                jni_sig!("()V"),
                &[],
            )?;
            for element in &elements {
                assert!(
                    element.is_garbage_collected(env)?,
                    "element leaked past its local frame"
                );
            }
            Ok(())
        })
        .unwrap();
    }
}

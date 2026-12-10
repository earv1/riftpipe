#[cfg(test)]
mod tests {
    use wasm_bindgen::prelude::*;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::{future_to_promise, JsFuture};
    use wasm_bindgen_test::wasm_bindgen_test;
    use riftpipe_core::recovery::Lookup;
    use crate::opfs;

    #[wasm_bindgen_test]
    async fn recovery_web_serializes_mark_mutations() {
        let topic = riftpipe_core::crypto::generate_secret();
        let key = format!("riftpipe:legacy-red:{topic:?}");
        let window = web_sys::window().unwrap();
        let store = window.local_storage().unwrap().unwrap();
        let (read_tx, read_rx) = futures_channel::oneshot::channel();
        let (release_tx, release_rx) = futures_channel::oneshot::channel();
        let a = JsFuture::from(future_to_promise({
            let (store, key) = (store.clone(), key.clone());
            async move {
                let before = store.get_item(&key)?.unwrap_or_default();
                read_tx.send(()).unwrap();
                release_rx.await.unwrap();
                store.set_item(&key, &(before + "A"))?;
                Ok(JsValue::UNDEFINED)
            }
        }));
        read_rx.await.unwrap();
        let iframe = js_sys::Function::new_no_args("const f = document.createElement('iframe'); document.body.append(f); return f;")
            .call0(&JsValue::NULL).unwrap();
        let other = js_sys::Reflect::get(&iframe, &"contentWindow".into()).unwrap();
        let eval = js_sys::Reflect::get(&other, &"eval".into()).unwrap().dyn_into::<js_sys::Function>().unwrap();
        let update = eval.call1(&other, &"key => localStorage.setItem(key, (localStorage.getItem(key) || '') + 'B')".into())
            .unwrap().dyn_into::<js_sys::Function>().unwrap();
        update.call1(&other, &key.clone().into()).unwrap();
        release_tx.send(()).unwrap();
        a.await.unwrap();
        let marks = store.get_item(&key).unwrap();
        store.remove_item(&key).unwrap();
        assert_eq!(marks.as_deref(), Some("AB"), "both marks must survive the read/write interleaving");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_checked_reads() {
        let topic = riftpipe_core::crypto::generate_secret();
        let root = opfs::board_root(&topic).await.unwrap();
        opfs::subdir(&root, "card.md", true).await.unwrap();
        let lookup = opfs::read_path_in(&topic, "card.md").await.map(Lookup::Found).unwrap_or(Lookup::Missing);
        assert!(matches!(lookup, Lookup::Unreadable(_)), "type mismatch is not an absent file: {lookup:?}");
    }
}

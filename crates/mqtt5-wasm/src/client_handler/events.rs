use mqtt5::broker::auth::Identity;
use mqtt5_protocol::packet::publish::PublishPacket;
use mqtt5_protocol::protocol::v5::properties::{PropertyId, PropertyValue};
use mqtt5_protocol::protocol::v5::reason_codes::ReasonCode;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

pub fn set_prop(obj: &js_sys::Object, key: &str, value: &JsValue) {
    let _ = js_sys::Reflect::set(obj, &key.into(), value);
}

pub fn fire_event<F>(callback: Option<js_sys::Function>, name: &'static str, build_obj: F)
where
    F: FnOnce(&js_sys::Object) + 'static,
{
    if let Some(cb) = callback {
        spawn_local(async move {
            let obj = js_sys::Object::new();
            build_obj(&obj);
            if let Err(e) = cb.call1(&JsValue::NULL, &obj) {
                tracing::debug!("{} callback failed: {:?}", name, e);
            }
        });
    }
}

pub fn fire_publish_refused(
    callback: Option<js_sys::Function>,
    publish: &PublishPacket,
    identity: Identity<'_>,
    is_will: bool,
) {
    let client_id = identity.client_id.to_string();
    let user_id = identity.user_id.map(str::to_string);
    let roles = identity.roles.to_vec();
    let topic = publish.topic_name.clone();
    let qos = publish.qos as u8;
    let payload = publish.payload.clone();
    let response_topic = match publish.properties.get(PropertyId::ResponseTopic) {
        Some(PropertyValue::Utf8String(topic)) => Some(topic.clone()),
        _ => None,
    };
    let correlation_data = match publish.properties.get(PropertyId::CorrelationData) {
        Some(PropertyValue::BinaryData(data)) => Some(data.clone()),
        _ => None,
    };
    let user_properties: Vec<(String, String)> = publish
        .properties
        .get_all(PropertyId::UserProperty)
        .unwrap_or_default()
        .iter()
        .filter_map(|value| match value {
            PropertyValue::Utf8StringPair(key, value) => Some((key.clone(), value.clone())),
            _ => None,
        })
        .collect();
    fire_event(callback, "on_publish_refused", move |obj| {
        set_prop(obj, "clientId", &client_id.into());
        set_prop(obj, "userId", &user_id.map_or(JsValue::NULL, JsValue::from));
        let roles_array = js_sys::Array::new();
        for role in &roles {
            roles_array.push(&JsValue::from_str(role));
        }
        set_prop(obj, "roles", &roles_array);
        set_prop(obj, "topic", &topic.into());
        set_prop(obj, "qos", &JsValue::from_f64(f64::from(qos)));
        set_prop(
            obj,
            "reasonCode",
            &JsValue::from_f64(f64::from(ReasonCode::NotAuthorized as u8)),
        );
        set_prop(obj, "payload", &js_sys::Uint8Array::from(payload.as_ref()));
        set_prop(
            obj,
            "responseTopic",
            &response_topic.map_or(JsValue::NULL, JsValue::from),
        );
        set_prop(
            obj,
            "correlationData",
            &correlation_data.map_or(JsValue::NULL, |data| {
                js_sys::Uint8Array::from(data.as_ref()).into()
            }),
        );
        let properties_array = js_sys::Array::new();
        for (key, value) in &user_properties {
            properties_array.push(&js_sys::Array::of2(
                &JsValue::from_str(key),
                &JsValue::from_str(value),
            ));
        }
        set_prop(obj, "userProperties", &properties_array);
        set_prop(obj, "isWill", &is_will.into());
    });
}

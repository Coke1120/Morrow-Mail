#![forbid(unsafe_code)]

use morrow_ipc_bridge::{EventChannel, InvokeChannel, Request, SendChannel, Surface};
use serde_json::{json, Value};

fn methods(surface: Surface) -> Vec<(&'static str, &'static str, &'static str)> {
    surface
        .methods()
        .iter()
        .map(|&(name, _)| match surface.method(name).unwrap() {
            Request::Invoke(channel) => (name, "invoke", channel.as_str()),
            Request::Send(channel) => (name, "send", channel.as_str()),
        })
        .collect()
}

fn inventory() -> Value {
    let renderer = Surface::Renderer;
    json!({
        "invoke": InvokeChannel::GENERIC.iter()
            .map(|name| renderer.invoke(name.as_str()).unwrap().as_str())
            .collect::<Vec<_>>(),
        "events": EventChannel::ALL.iter()
            .map(|name| renderer.subscribe(name.as_str()).unwrap().as_str())
            .collect::<Vec<_>>(),
        "allInvokes": InvokeChannel::ALL.iter().map(|channel| channel.as_str()).collect::<Vec<_>>(),
        "sends": SendChannel::ALL.iter().map(|channel| channel.as_str()).collect::<Vec<_>>(),
        "morrow": methods(renderer),
        "aiSetup": methods(Surface::AiSetup),
        "receiptPdf": methods(Surface::ReceiptPdf),
    })
}

fn main() {
    println!("{}", inventory());
}

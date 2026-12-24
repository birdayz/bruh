//! stage-3 bridge: tool results are still drawn from core's `Item` until
//! their renderers read `pb::ToolResult`; removed with them.

use bruh_proto::pb;

pub fn item(result: &pb::ToolResult) -> bruh_core::Item {
    bruh_web::proto_conv::entry_to_item(&pb::Entry {
        kind: Some(crate::entry::Kind::ToolResult(Box::new(result.clone()))),
        ..Default::default()
    })
    .expect("a tool result entry")
}

pub fn entry(item: &bruh_core::Item) -> pb::Entry {
    bruh_web::proto_conv::item_to_entry(item)
}

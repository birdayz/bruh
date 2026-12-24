//! Lossless projection between core provider IDs and the protocol.

use bruh_core::provider::ProviderId;

use crate::proto::bruh::web::v1 as pb;

pub fn to_proto(id: &ProviderId) -> pb::ProviderIdentity {
    pb::ProviderIdentity {
        r#type: id.kind.clone(),
        name: id.name.clone(),
        ..Default::default()
    }
}

pub fn from_proto(id: &pb::ProviderIdentity) -> ProviderId {
    ProviderId::new(&id.r#type, &id.name)
}

//! Lossless projection between core provider IDs and the browser protocol.

use bruh_core::provider::ProviderId;

use crate::proto::bruh::web::v1 as pb;

impl From<&ProviderId> for pb::ProviderIdentity {
    fn from(id: &ProviderId) -> Self {
        Self {
            r#type: id.kind.clone(),
            name: id.name.clone(),
            ..Default::default()
        }
    }
}

impl From<&pb::ProviderIdentity> for ProviderId {
    fn from(id: &pb::ProviderIdentity) -> Self {
        Self::new(&id.r#type, &id.name)
    }
}

use crate::id_allocator::{AllocError, IdAllocator};
use std::sync::Arc;

/// The resource provider for a particular session that only handles creation and cleanup.
pub struct Session {
    id: u32,
    allocator: Arc<dyn IdAllocator>,
}

impl Session {
    pub fn new(allocator: Arc<dyn IdAllocator>) -> Result<Session, AllocError> {
        let id = allocator.alloc()?;
        Ok(Session { id, allocator })
    }

    pub async fn cleanup(self) {
        self.allocator.free(self.id);
    }
}

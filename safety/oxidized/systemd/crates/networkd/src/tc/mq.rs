//! `mq.c`

use std::borrow::Cow;

use super::qdisc::QDiscVTable;

#[derive(Clone, Default)]
pub struct ClassfulMultiQueueing;

impl QDiscVTable for ClassfulMultiQueueing {
    fn tca_kind(&self) -> Cow<'static, str> {
        "mq".into()
    }
}

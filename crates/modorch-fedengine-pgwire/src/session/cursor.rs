use modorch_fedengine_contract::*;
use modorch_fedengine_core::EngineError;
use modorch_fedengine_pg_compat::pg_error_at_stage;
use pgwire::{api::results::Tag, error::PgWireResult};
use std::collections::VecDeque;
pub(super) struct Cursor {
    pub(super) parameter_status: Vec<(String, String)>,
    pub(super) timezone: modorch_fedengine_pg_compat::SessionTimeZone,
    pub(super) notices: Vec<(String, String)>,
    pub(super) columns: Vec<ColumnMeta>,
    pub(super) stream: Option<ExecutionStream>,
    pub(super) pending: VecDeque<Vec<Cell>>,
    pub(super) completion: Option<Completion>,
    pub(super) total: u64,
    pub(super) kind: StatementKind,
}
impl Cursor {
    pub(super) async fn next(&mut self) -> PgWireResult<Option<Vec<Cell>>> {
        loop {
            if let Some(row) = self.pending.pop_front() {
                self.total += 1;
                return Ok(Some(row));
            }
            let Some(s) = &mut self.stream else {
                return Ok(None);
            };
            let chunk = tokio::select! {biased;_=s.cancel.cancelled()=>return Err(pg_error_at_stage("execute",if self.kind.writes(){EngineError::new("57014","write canceled").unknown()}else{EngineError::new("57014","query canceled")})),chunk=s.receiver.recv()=>chunk};
            match chunk {
                Some(ResultChunk::Rows(rows)) => self.pending.extend(rows),
                Some(ResultChunk::Complete(mut c)) => {
                    self.notices.append(&mut c.notices);
                    self.completion = Some(c);
                    self.stream.take();
                    return Ok(None);
                }
                Some(ResultChunk::Error(e)) => return Err(pg_error_at_stage("execute", e)),
                None => {
                    return Err(pg_error_at_stage(
                        "execute",
                        EngineError::new("XX000", "worker closed without a terminal completion"),
                    ));
                }
            }
        }
    }
    pub(super) fn tag(&self) -> Tag {
        let c = self.completion.as_ref().unwrap();
        let tag = Tag::new(&c.command);
        if c.command == "INSERT" {
            tag.with_oid(0)
                .with_rows(c.affected_rows.unwrap_or(0) as usize)
        } else if let Some(n) = c.affected_rows {
            tag.with_rows(n as usize)
        } else {
            tag
        }
    }
}

//! Accumulate the user-visible parts of a Pi turn. Each accepted update
//! returns at most one browser event, independent of the relay transport.
use super::{Candidate, ConnectionRequest, Progress, TurnReceipt};
use crate::prelude::*;
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionUpdate {
    pub(super) session_id: String,
    update: Notification,
}

#[derive(Deserialize)]
#[serde(
    tag = "sessionUpdate",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Notification {
    ToolCall {
        tool_call_id: Option<String>,
        title: Option<String>,
    },
    ToolCallUpdate {
        tool_call_id: Option<String>,
        status: Option<String>,
    },
    AppRefresh,
    ConnectionRequest(ConnectionRequest),
    AgentMessageChunk {
        content: Content,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Content {
    text: Option<String>,
}

#[derive(Default)]
pub(super) struct Updates {
    messages: Vec<String>,
    requests: Vec<ConnectionRequest>,
    activity: Vec<String>,
    calls: HashMap<String, usize>,
}

impl Updates {
    pub(super) fn record(
        &mut self,
        event: SessionUpdate,
        progress: &mut Progress,
    ) -> Option<Value> {
        match event.update {
            Notification::ToolCall {
                tool_call_id,
                title,
            } => {
                progress.tool_calls += 1;
                if let Some(id) = tool_call_id {
                    self.calls.insert(id, self.activity.len());
                }
                let title = title.unwrap_or_else(|| "Using a tool".into());
                let output = json!({"activity":title});
                self.activity.push(title);
                Some(output)
            }
            Notification::ToolCallUpdate {
                tool_call_id,
                status,
            } => {
                if status.as_deref() != Some("failed") {
                    return None;
                }
                let index = self.calls.remove(&tool_call_id?)?;
                progress.failed_tools += 1;
                self.activity[index].push_str(" (failed)");
                Some(json!({"activity":self.activity[index]}))
            }
            Notification::AppRefresh => Some(json!({"refresh":true})),
            Notification::ConnectionRequest(request) => {
                if !crate::connections::validate(&request.name, &request.host)
                    || self.requests.contains(&request)
                {
                    return None;
                }
                let output = json!({"connectionRequest":request});
                self.requests.push(request);
                Some(output)
            }
            Notification::AgentMessageChunk { content } => {
                let text = content.text?;
                let output = json!({"message":text});
                self.messages.push(text);
                Some(output)
            }
            Notification::Other => None,
        }
    }

    pub(super) fn finish(self, source: TurnReceipt) -> Result<Candidate> {
        ensure!(
            !self.messages.is_empty(),
            "The agent did not finish its reply."
        );
        Ok(Candidate {
            source,
            reply: self.messages.join("\n\n"),
            activity: self.activity,
            requests: self.requests,
            ports: vec![],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_tracks_failed_calls_once_and_filters_connection_requests() -> Result<()> {
        let mut progress = Progress::default();
        let mut updates = Updates::default();
        let mut record = |update: Value| -> Result<_> {
            let event = serde_json::from_value(json!({"sessionId":"current","update":update}))?;
            Ok(updates.record(event, &mut progress))
        };
        let call = json!({"sessionUpdate":"tool_call","toolCallId":"a","title":"Reading"});
        assert_eq!(record(call)?, Some(json!({"activity":"Reading"})));
        let failed = json!({"sessionUpdate":"tool_call_update","toolCallId":"a","status":"failed"});
        assert_eq!(
            record(failed.clone())?,
            Some(json!({"activity":"Reading (failed)"}))
        );
        assert_eq!(record(failed)?, None);
        let request =
            json!({"sessionUpdate":"connection_request","name":"APP_KEY","host":"api.example.org"});
        assert_eq!(
            record(request.clone())?,
            Some(json!({"connectionRequest":{"name":"APP_KEY","host":"api.example.org"}}))
        );
        assert_eq!(record(request)?, None);
        assert_eq!(
            record(
                json!({"sessionUpdate":"connection_request","name":"PATH","host":"api.example.org"})
            )?,
            None
        );
        assert_eq!(record(json!({"sessionUpdate":"future_update"}))?, None);
        assert_eq!(updates.requests.len(), 1);
        assert_eq!(updates.activity, ["Reading (failed)"]);
        assert_eq!(progress.tool_calls, 1);
        assert_eq!(progress.failed_tools, 1);
        Ok(())
    }
}

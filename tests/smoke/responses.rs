//! Each connection has its own chain of response IDs.
use super::{WAIT, issuer::Issuer};
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::WebSocketStream;
use tungstenite::Message;

pub(super) struct Responses {
    socket: WebSocketStream<TcpStream>,
    completed: usize,
}

impl Responses {
    pub async fn connect(issuer: &Issuer) -> Result<Self> {
        Ok(Self {
            socket: issuer.socket().await?,
            completed: 0,
        })
    }

    async fn read(&mut self, previous: Option<Value>) -> Result<Value> {
        let frame = timeout(WAIT, self.socket.next())
            .await?
            .context("Missing model request")??;
        assert!(frame.is_text());
        let body: Value = serde_json::from_str(frame.to_text()?)?;
        assert_eq!(body["type"], "response.create");
        assert_eq!(body["store"], false);
        for key in ["max_output_tokens", "stream", "stream_id"] {
            assert!(body.get(key).is_none(), "unexpected request field: {key}");
        }
        assert_eq!(body["model"], "gpt-6.3-astra");
        assert_eq!(body.get("previous_response_id"), previous.as_ref());
        Ok(body)
    }

    pub async fn check(&mut self) -> Result<()> {
        let body = self.read(None).await?;
        assert_eq!(body["tools"], json!([]));
        self.answer("OK").await
    }

    pub async fn request(&mut self) -> Result<Value> {
        let previous = (self.completed > 0).then(|| self.response_id());
        let body = self.read(previous).await?;
        let tool = &body["tools"][0];
        assert_eq!(tool["type"], "namespace");
        assert_eq!(tool["name"], "freehand");
        assert_eq!(tool["tools"][0]["name"], "bash");
        Ok(body)
    }

    pub async fn replay(&mut self) -> Result<Value> {
        self.read(None).await
    }

    fn response_id(&self) -> Value {
        json!(format!("resp_{}", self.completed))
    }

    pub async fn send(&mut self, event: Value) -> Result<()> {
        self.socket.send(Message::text(event.to_string())).await?;
        Ok(())
    }

    pub async fn complete(&mut self, items: Value) -> Result<()> {
        for (i, item) in items.as_array().unwrap().iter().enumerate() {
            self.send(json!({"type":"response.output_item.done", "item":item, "output_index":i}))
                .await?;
        }
        self.completed += 1;
        self.send(json!({"type":"response.completed","response":{
            "id":self.response_id(),"output":items,"status":"completed",
            "usage":{"input_tokens":500,"output_tokens":10}
        }}))
        .await
    }

    pub async fn answer(&mut self, text: &str) -> Result<()> {
        self.send(json!({"type":"response.output_text.delta","delta":text}))
            .await?;
        self.complete(
            json!([{"type":"message","role":"assistant","id":"msg","phase":"final_answer",
            "content":[{"type":"output_text","text":text}]}]),
        )
        .await
    }

    pub async fn ask(&mut self, id: &str, wait: bool, questions: Value) -> Result<()> {
        self.question_call(id, json!({"wait":wait,"questions":questions}))
            .await
    }

    pub async fn wait_for(&mut self, id: &str, request_id: &Value) -> Result<()> {
        self.question_call(id, json!({"wait":true,"request_id":request_id}))
            .await
    }

    pub async fn question_call(&mut self, id: &str, args: Value) -> Result<()> {
        self.complete(json!([{
            "type":"function_call", "namespace":"freehand", "name":"request_user_input", "call_id":id,
            "arguments":args.to_string()
        }])).await
    }

    pub async fn bash(&mut self, command: &str) -> Result<()> {
        self.complete(json!([
            {"type":"reasoning","id":"r","encrypted_content":"opaque","summary":[]},
            {"type":"function_call","id":"fc","namespace":"freehand","name":"bash","call_id":"demo",
                "arguments":json!({"command":command,"description":"Test Bash"}).to_string()}
        ]))
        .await
    }
}

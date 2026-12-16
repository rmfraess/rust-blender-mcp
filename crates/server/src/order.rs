//! Arrival order of tool calls. rmcp handles every request in a task of its
//! own and those tasks may start in any order, so calls a client sends
//! without waiting for the answers could reach Blender swapped. Each call is
//! stamped when it is read, waits until every earlier call has been sent to
//! Blender (or has finished without sending anything), and lets the next one
//! go as soon as it holds the connection's writer. Only the sending is
//! ordered: replies, image encoding and everything after still overlap.

use rmcp::RoleServer;
use rmcp::model::{ClientRequest, GetExtensions, JsonRpcMessage};
use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::{IntoTransport, Transport};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::watch;

/// What a call may touch, which decides what it has to wait for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Target {
    /// The instance the call names.
    Instance(u64),
    /// Starting a Blender: it has no pid yet, so no call can name it.
    Launch,
    /// The active instance, or the server itself.
    #[default]
    Any,
}

impl Target {
    fn of(tool: &str, args: Option<&Map<String, Value>>) -> Self {
        let arg = |name| args.and_then(|a| a.get(name));
        if tool == "session" {
            return match arg("action").and_then(Value::as_str) {
                Some("launch") => Self::Launch,
                _ => Self::Any,
            };
        }
        arg("instance")
            .and_then(Value::as_u64)
            .map_or(Self::Any, Self::Instance)
    }

    /// Whether a call for `later` must not overtake an earlier one for this.
    fn holds_back(self, later: Self) -> bool {
        match (self, later) {
            (Self::Instance(a), Self::Instance(b)) => a == b,
            (Self::Launch, Self::Instance(_)) => false,
            _ => true,
        }
    }
}

#[derive(Default)]
struct Line {
    /// Stamps handed out so far.
    issued: u64,
    /// The calls not yet let through.
    waiting: BTreeMap<u64, Target>,
}

/// The place of one call in the line. Dropping it lets the next call go.
pub struct Turn {
    seq: u64,
    target: Target,
    line: Arc<watch::Sender<Line>>,
}

impl Turn {
    /// Waits until every earlier call that could touch the same Blender has
    /// been sent or has finished.
    pub async fn wait(&self) {
        let mut rx = self.line.subscribe();
        // The sender lives in self, so the channel cannot close.
        let _ = rx
            .wait_for(|line| {
                !line
                    .waiting
                    .range(..self.seq)
                    .any(|(_, earlier)| earlier.holds_back(self.target))
            })
            .await;
    }

    /// Lets the calls behind this one go. Only the first call counts.
    pub fn release(&self) {
        self.line
            .send_if_modified(|line| line.waiting.remove(&self.seq).is_some());
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.release();
    }
}

/// Hands out turns in the order calls arrive.
#[derive(Clone, Default)]
pub struct Order {
    line: Arc<watch::Sender<Line>>,
}

impl Order {
    pub fn stamp(&self, target: Target) -> Arc<Turn> {
        let mut seq = 0;
        self.line.send_modify(|line| {
            seq = line.issued;
            line.issued += 1;
            line.waiting.insert(seq, target);
        });
        Arc::new(Turn {
            seq,
            target,
            line: self.line.clone(),
        })
    }
}

tokio::task_local! {
    static CURRENT: Arc<Turn>;
}

/// Runs a call once its turn has come; without a turn, right away.
pub async fn in_turn<F: Future>(turn: Option<Arc<Turn>>, call: F) -> F::Output {
    match turn {
        Some(turn) => {
            turn.wait().await;
            CURRENT.scope(turn, call).await
        }
        None => call.await,
    }
}

tokio::task_local! {
    static KEPT: ();
}

/// Runs a send that must not let the next call go: the same tool call sends
/// again, and no other call may come between the two.
pub async fn keeping_turn<F: Future>(send: F) -> F::Output {
    KEPT.scope((), send).await
}

/// Lets the call after the running one go: it holds the writer to Blender, or
/// has nothing to send. Does nothing outside a stamped call.
pub fn let_next_go() {
    if KEPT.try_with(|_| ()).is_err() {
        let _ = CURRENT.try_with(|turn| turn.release());
    }
}

/// A transport that stamps each tool call with its turn as it is read.
pub struct Stamped<T> {
    inner: T,
    order: Order,
}

/// Wraps a transport so that its tool calls are stamped as they are read.
pub fn stamped<A, E>(
    io: impl IntoTransport<RoleServer, E, A>,
) -> Stamped<impl Transport<RoleServer, Error = E>>
where
    E: std::error::Error + Send + Sync + 'static,
{
    Stamped {
        inner: io.into_transport(),
        order: Order::default(),
    }
}

impl<T: Transport<RoleServer>> Transport<RoleServer> for Stamped<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        let mut message = self.inner.receive().await;
        if let Some(JsonRpcMessage::Request(request)) = &mut message
            && let ClientRequest::CallToolRequest(call) = &request.request
        {
            let target = Target::of(&call.params.name, call.params.arguments.as_ref());
            let turn = self.order.stamp(target);
            request.request.extensions_mut().insert(turn);
        }
        message
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    fn three(order: &Order) -> (Arc<Turn>, Arc<Turn>, Arc<Turn>) {
        let stamp = || order.stamp(Target::Any);
        (stamp(), stamp(), stamp())
    }

    #[tokio::test]
    async fn a_slow_call_only_holds_back_calls_that_could_meet_it() {
        let order = Order::default();
        let launch = order.stamp(Target::Launch);
        let one = order.stamp(Target::Instance(1));
        let two = order.stamp(Target::Instance(2));
        let again = order.stamp(Target::Instance(1));
        let any = order.stamp(Target::Any);
        let soon = Duration::from_secs(5);
        // Named calls go past a launch, and past other instances.
        tokio::time::timeout(soon, two.wait()).await.expect("two");
        tokio::time::timeout(soon, one.wait()).await.expect("one");
        let waiting = tokio::spawn(async move {
            again.wait().await;
            drop(again);
            any.wait().await;
        });
        settle().await;
        assert!(!waiting.is_finished(), "same instance, in order");
        drop(one);
        settle().await;
        assert!(!waiting.is_finished(), "a call for any waits for all");
        drop((launch, two));
        tokio::time::timeout(soon, waiting)
            .await
            .expect("all gone")
            .unwrap();
    }

    #[test]
    fn a_call_is_aimed_at_what_its_arguments_name() {
        let args = |json: Value| json.as_object().cloned();
        let of = |tool, json| Target::of(tool, args(json).as_ref());
        use serde_json::json;
        assert_eq!(of("scene", json!({"instance": 7})), Target::Instance(7));
        assert_eq!(of("scene", json!({})), Target::Any);
        assert_eq!(of("session", json!({"action": "launch"})), Target::Launch);
        assert_eq!(
            of("session", json!({"action": "use", "pid": 7})),
            Target::Any
        );
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn calls_go_in_stamp_order_whatever_order_they_start_in() {
        let order = Order::default();
        let turns: Vec<_> = (0..32).map(|_| order.stamp(Target::Any)).collect();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        // Start them last first.
        for turn in turns.into_iter().rev() {
            let sent = sent.clone();
            tasks.push(tokio::spawn(in_turn(Some(turn), async move {
                tokio::task::yield_now().await;
                sent.lock().unwrap().push(CURRENT.with(|t| t.seq));
                let_next_go();
            })));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(*sent.lock().unwrap(), (0..32).collect::<Vec<u64>>());
    }

    #[tokio::test]
    async fn a_call_waits_until_every_earlier_one_has_gone() {
        let order = Order::default();
        let (first, second, third) = three(&order);
        let waiting = tokio::spawn(async move { third.wait().await });
        // The second one going early does not let the third pass the first.
        second.release();
        settle().await;
        assert!(!waiting.is_finished());
        // A call that ends without sending anything lets the line move on.
        drop(first);
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the third call goes")
            .unwrap();
    }

    #[tokio::test]
    async fn a_kept_turn_is_let_go_by_the_send_after_it() {
        let order = Order::default();
        let (first, second) = (order.stamp(Target::Any), order.stamp(Target::Any));
        let waiting = tokio::spawn(async move { second.wait().await });
        in_turn(Some(first), async {
            keeping_turn(async { let_next_go() }).await;
            settle().await;
            assert!(!waiting.is_finished(), "nothing may come between");
            let_next_go();
            waiting.await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_call_does_not_block_the_line() {
        let order = Order::default();
        let (first, second, third) = three(&order);
        let cancelled = tokio::spawn(in_turn(Some(second), std::future::pending::<()>()));
        let waiting = tokio::spawn(async move { third.wait().await });
        settle().await;
        cancelled.abort();
        first.release();
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the third call goes")
            .unwrap();
    }

    #[tokio::test]
    async fn releasing_twice_or_outside_a_call_changes_nothing() {
        let_next_go();
        let order = Order::default();
        let (first, second, third) = three(&order);
        first.release();
        first.release();
        second.wait().await;
        let waiting = tokio::spawn(async move { third.wait().await });
        settle().await;
        assert!(
            !waiting.is_finished(),
            "the third call must wait for the second"
        );
        drop(second);
        waiting.await.unwrap();
    }

    #[tokio::test]
    async fn only_tool_calls_are_stamped_and_in_arrival_order() {
        let (client, server) = tokio::io::duplex(4096);
        let mut transport = stamped(tokio::io::split(server));
        let (_, mut write) = tokio::io::split(client);
        let lines = [
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"scene","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"scene","arguments":{}}}"#,
        ];
        for line in lines {
            tokio::io::AsyncWriteExt::write_all(&mut write, format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }
        let mut stamps = Vec::new();
        for _ in lines {
            let Some(JsonRpcMessage::Request(request)) = transport.receive().await else {
                panic!("a request");
            };
            stamps.push(
                request
                    .request
                    .extensions()
                    .get::<Arc<Turn>>()
                    .map(|t| t.seq),
            );
        }
        assert_eq!(stamps, [Some(0), None, Some(1)]);
    }
}

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::{InterpError, Result};
use crate::value::Value;

fn mpsc_channel(args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "channel() takes no arguments".to_string()));
    }
    let q = Rc::new(RefCell::new(VecDeque::new()));
    Ok(Value::Tuple(vec![
        Value::ChannelSender(q.clone()),
        Value::ChannelReceiver(q),
    ]))
}

fn sender_send(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("send: expected 1 argument, got {}", args.len())));
    }
    match receiver {
        Value::ChannelSender(q) => {
            q.borrow_mut().push_back(args[0].clone());
            // Real Rust returns Result<(), SendError>; we always succeed.
            Ok(Value::Enum {
                type_name: "Result".into(),
                variant: "Ok".into(),
                payload: crate::value::EnumPayload::Tuple(vec![Value::Unit]),
            })
        }
        other => Err(InterpError::at(span, format!("not a Sender: {other}"))),
    }
}

fn sender_clone(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "Sender::clone takes no arguments".to_string()));
    }
    match receiver {
        Value::ChannelSender(q) => Ok(Value::ChannelSender(q)),
        other => Err(InterpError::at(span, format!("not a Sender: {other}"))),
    }
}

fn receiver_recv(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "recv takes no arguments".to_string()));
    }
    match receiver {
        Value::ChannelReceiver(q) => {
            let popped = q.borrow_mut().pop_front();
            Ok(match popped {
                Some(v) => Value::Enum {
                    type_name: "Result".into(),
                    variant: "Ok".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![v]),
                },
                None => Value::Enum {
                    type_name: "Result".into(),
                    variant: "Err".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![Value::Str(
                        "channel disconnected".into(),
                    )]),
                },
            })
        }
        other => Err(InterpError::at(span, format!("not a Receiver: {other}"))),
    }
}

fn receiver_try_recv(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "try_recv takes no arguments".to_string()));
    }
    match receiver {
        Value::ChannelReceiver(q) => {
            let popped = q.borrow_mut().pop_front();
            Ok(match popped {
                Some(v) => Value::Enum {
                    type_name: "Result".into(),
                    variant: "Ok".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![v]),
                },
                None => Value::Enum {
                    type_name: "Result".into(),
                    variant: "Err".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![Value::Str(
                        "empty".into(),
                    )]),
                },
            })
        }
        other => Err(InterpError::at(span, format!("not a Receiver: {other}"))),
    }
}

fn join_handle_join(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "join takes no arguments".to_string()));
    }
    match receiver {
        // The closure already ran synchronously when `thread::spawn`
        // returned, and we stored a `Result` (Ok on success, Err on
        // panic) in the JoinHandle. Just unwrap one level of the box.
        Value::JoinHandle(v) => Ok(*v),
        other => Err(InterpError::at(span, format!("not a JoinHandle: {other}"))),
    }
}

pub(super) fn register(t: &mut BuiltinTable) {
    t.register("mpsc::channel", mpsc_channel);
    t.register("std::sync::mpsc::channel", mpsc_channel);
    t.register("channel", mpsc_channel);

    t.register_method("Sender", "send", sender_send);
    t.register_method("Sender", "clone", sender_clone);
    t.register_method("Receiver", "recv", receiver_recv);
    t.register_method("Receiver", "try_recv", receiver_try_recv);

    t.register_method("JoinHandle", "join", join_handle_join);
}

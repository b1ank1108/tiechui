use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

/// A persisted dispatch and, for a task result, its position in that dispatch.
pub(crate) fn encode(dispatch_id: &str, task: Option<usize>) -> String {
    let dispatch = URL_SAFE_NO_PAD.encode(dispatch_id);
    match task {
        Some(index) => format!("{dispatch}.{index}"),
        None => dispatch,
    }
}

pub(crate) fn decode(result_id: &str) -> Option<(String, Option<usize>)> {
    let (dispatch, task) = match result_id.split_once('.') {
        Some((dispatch, index)) => (dispatch, Some(index.parse().ok()?)),
        None => (result_id, None),
    };
    let dispatch = String::from_utf8(URL_SAFE_NO_PAD.decode(dispatch).ok()?).ok()?;
    Some((dispatch, task))
}

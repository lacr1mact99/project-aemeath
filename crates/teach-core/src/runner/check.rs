//! `expect` / `skip_if` (data-model §Condition). Giá trị `None` = chưa biết.
use std::collections::HashMap;

use crate::platform::uia::UiaError;
use crate::platform::{Desktop, ElementRef};
use crate::skill::{self, Condition, Selector};

use super::resolve;

pub fn eval(
    d: &dyn Desktop,
    c: &Condition,
    target: Option<&ElementRef>,
    inputs: &HashMap<String, String>,
) -> Result<Option<bool>, UiaError> {
    let sub = |s: &str| skill::substitute(s, inputs);
    let fg = d.foreground();
    Ok(match c {
        Condition::WindowTitleContains(t) => fg.map(|w| w.title.to_lowercase().contains(&sub(t).to_lowercase())),
        Condition::FocusedProcess(p) => fg.map(|w| w.process.eq_ignore_ascii_case(&sub(p))),
        Condition::ElementExists(sel) => match fg {
            Some(w) => count(d, &w, sel, inputs)?.map(|n| n > 0),
            None => None,
        },
        Condition::ElementAbsent(sel) => match fg {
            Some(w) => count(d, &w, sel, inputs)?.map(|n| n == 0),
            None => None,
        },
        Condition::TargetValueEquals(v) => match target {
            None => None,
            Some(el) => match d.value(el) {
                Ok(cur) => Some(cur == sub(v)),
                Err(UiaError::TargetUnresponsive) => return Err(UiaError::TargetUnresponsive),
                Err(UiaError::Failed(_)) => Some(false),
            },
        },
    })
}

fn count(
    d: &dyn Desktop,
    w: &crate::platform::window::WindowInfo,
    sel: &Selector,
    inputs: &HashMap<String, String>,
) -> Result<Option<usize>, UiaError> {
    resolve::count_matches(d, w, &resolve::substitute_selector(sel, inputs))
}

pub fn eval_all(
    d: &dyn Desktop,
    conds: &[Condition],
    target: Option<&ElementRef>,
    inputs: &HashMap<String, String>,
) -> Result<Vec<Option<bool>>, UiaError> {
    conds.iter().map(|c| eval(d, c, target, inputs)).collect()
}

pub fn all_true(v: &[Option<bool>]) -> bool {
    v.iter().all(|x| *x == Some(true))
}

/// FR-018 nấc 0b: bước có thể kết thúc ở `verified` khi có ít nhất một điều kiện sai hoặc chưa biết.
pub fn can_verify(pre: &[Option<bool>]) -> bool {
    !pre.is_empty() && !all_true(pre)
}

/// FR-020 `verified`: ít nhất một điều kiện **sai** ngay trước khi gửi.
pub fn had_false(pre: &[Option<bool>]) -> bool {
    pre.contains(&Some(false))
}

//! Statements and filters on the history of elements: `retro`, `timeline`,
//! `(changed)`, `(user_touched)`, `(uid_touched)`.

use super::Engine;
use super::query::{Plan, QElem};
use super::set::{Derived, Set};
use crate::model::*;
use crate::ql::ast::{Expr, Stmt};
use crate::update::Stored;
use anyhow::Result;
use rustc_hash::FxHashSet as HashSet;
use std::io::Write;

impl<'s, W: Write> Engine<'s, W> {
    /// `retro`: the block sees the data of its date. Sets made in the block
    /// stay in the block, as with C++ `pop_stack_frame`.
    pub fn retro(&mut self, date: &Expr, body: &[Stmt]) -> Result<()> {
        let at = parse_stamp(&self.eval_global(date)?);
        if at == 0 {
            return Ok(());
        }
        let saved = self.f.time();
        let keys = self.set_keys.clone();
        self.push_frame();
        self.f.set_time(at);
        let r = self.exec_block(body);
        self.f.set_time(saved);
        self.set_keys = keys;
        self.drop_frame();
        r
    }

    /// `timeline`: a derived element per version of an element.
    pub fn timeline(&mut self, etype: ElemType, id: Id, version: u32) -> Result<Set> {
        let versions = match etype {
            ElemType::Node => self.f.versions::<Node>(&[id])?,
            ElemType::Way => self.f.versions::<Way>(&[id])?,
            _ => self.f.versions::<Relation>(&[id])?,
        };
        let mut metas = versions.get(&id).cloned().unwrap_or_default();
        metas.dedup_by_key(|m| m.version);
        let mut out = Set::default();
        for (i, m) in metas.iter().enumerate() {
            if version != 0 && version != m.version {
                continue;
            }
            self.derived_counter += 1;
            let mut tags = vec![
                ("reftype".to_string(), etype.name().to_string()),
                ("ref".to_string(), id.to_string()),
                ("refversion".to_string(), m.version.to_string()),
                ("created".to_string(), format_timestamp(m.timestamp)),
            ];
            if let Some(next) = metas.get(i + 1) {
                tags.push(("expired".to_string(), format_timestamp(next.timestamp)));
            }
            out.derived.push(Derived {
                tname: "timeline".into(),
                id: self.derived_counter,
                tags: tags.into(),
                geom: None,
            });
        }
        Ok(out)
    }

    /// The time span of `(changed…)`: `changed.cc:298`. `NOW` as a date of
    /// the filter means absent; `(NOW, NOW)` gives an empty result.
    pub fn changed_span(&self, since: Stamp, until: Stamp) -> (Stamp, Stamp) {
        let (from, to, at) = (self.diff_from, self.diff_to, self.f.time());
        let after = |t: Stamp| if t == NOW { NOW } else { t + 1 };
        let in_diff = from != to;
        if since == NOW && until == NOW {
            if in_diff {
                (after(from), after(to))
            } else if at != NOW {
                (at + 1, NOW)
            } else {
                (NOW, NOW)
            }
        } else if since == until {
            if in_diff {
                if since == from || since == to {
                    (after(from), after(to))
                } else {
                    (NOW, NOW)
                }
            } else if at != NOW {
                (since.min(at) + 1, since.max(at) + 1)
            } else {
                (since + 1, NOW)
            }
        } else {
            (since + 1, until + 1)
        }
    }

    /// Keep elements with a version by one of the users of each `touched` filter.
    pub fn filter_touched<T: QElem>(&mut self, mut cands: Vec<T>, plan: &Plan) -> Result<Vec<T>> {
        let mut uid_sets: Vec<HashSet<u32>> = plan
            .touched_uids
            .iter()
            .map(|u| u.iter().copied().filter(|x| *x != 0).collect())
            .collect();
        for names in &plan.touched_users {
            uid_sets.push(self.f.snap.uids_for_names(names)?.into_iter().collect());
        }
        let ids: Vec<Id> = cands.iter().map(Stored::id).collect();
        let versions = self.f.versions::<T>(&ids)?;
        cands.retain(|e| {
            versions.get(&e.id()).is_some_and(|v| {
                uid_sets
                    .iter()
                    .all(|s| v.iter().any(|m| s.contains(&m.uid)))
            })
        });
        Ok(cands)
    }
}

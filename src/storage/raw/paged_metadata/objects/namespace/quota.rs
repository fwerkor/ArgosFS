//! Snapshot-scoped directory quotas. Membership counts track the number
//! of reachable directory links to each regular file in each quota.
//! A file is charged once per quota irrespective of hardlink multiplicity.
use super::*;

const MAX_ANCESTORS: usize = 1024;
// Large cross-quota subtree moves need a separately staged transaction.
// Refuse before publication instead of exhausting memory or partially moving.
const MAX_SUBTREE_FILES: usize = 32768;

pub(in crate::storage::raw::paged_metadata::objects) fn ancestors(
    tx: &Edit<'_>,
    view: &str,
    mut dir: u64,
) -> Result<BTreeSet<u64>> {
    let mut result = BTreeSet::new();
    for _ in 0..MAX_ANCESTORS {
        let n = inode(tx, view, dir)?;
        if n.kind != NamespaceKind::Directory || n.links == 0 {
            return Err(corrupt("invalid quota ancestor"));
        }
        if n.quota_limit.is_some() {
            result.insert(dir);
        }
        if dir == 1 {
            return Ok(result);
        }
        dir = n.parent;
    }
    Err(invalid("quota ancestry limit"))
}
fn file_counts(tx: &Edit<'_>, view: &str, root: u64) -> Result<BTreeMap<u64, u64>> {
    let mut counts = BTreeMap::<u64, u64>::new();
    let mut dirs = BTreeSet::new();
    let mut stack = vec![root];
    let mut visits = 0usize;
    while let Some(id) = stack.pop() {
        visits += 1;
        if visits > MAX_SUBTREE_FILES * 4 || stack.len() > MAX_SUBTREE_FILES * 4 {
            return Err(invalid(
                "cross-quota subtree transaction exceeds edge budget",
            ));
        }

        let node = inode(tx, view, id)?;
        match node.kind {
            NamespaceKind::File => {
                let count = counts.entry(id).or_default();
                *count = count
                    .checked_add(1)
                    .ok_or_else(|| corrupt("quota membership overflow"))?;
                if counts.len() > MAX_SUBTREE_FILES {
                    return Err(invalid(
                        "cross-quota subtree transaction exceeds file budget",
                    ));
                }
            }
            NamespaceKind::Directory => {
                if !dirs.insert(id) {
                    return Err(corrupt("quota subtree cycle"));
                }
                if dirs.len() > MAX_SUBTREE_FILES {
                    return Err(invalid(
                        "cross-quota subtree transaction exceeds directory budget",
                    ));
                }
                let mut after = None;
                loop {
                    let (entries, more) = tx.ns_page(view, id, after.as_deref(), 128)?;
                    if stack.len() + entries.len() > MAX_SUBTREE_FILES * 4 {
                        return Err(invalid(
                            "cross-quota subtree transaction exceeds edge budget",
                        ));
                    }
                    stack.extend(entries.iter().map(|(_, child)| *child));
                    after = entries.last().map(|e| e.0.clone());
                    if !more {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(counts)
}
fn membership(tx: &Edit<'_>, view: &str, file: u64, quota: u64) -> Result<u64> {
    match tx.ns_get(view, &NsKey::QuotaMember(file, quota))? {
        Some(NsValue::QuotaMember(count)) if count > 0 => Ok(count),
        None => Ok(0),
        _ => Err(corrupt("invalid quota membership record")),
    }
}
fn set_membership(tx: &mut Edit<'_>, view: &str, file: u64, quota: u64, count: u64) -> Result<()> {
    tx.ns_set(
        view,
        NsKey::QuotaMember(file, quota),
        (count > 0).then_some(NsValue::QuotaMember(count)),
    )
}
fn change_quota(tx: &mut Edit<'_>, view: &str, quota: u64, delta: i128) -> Result<()> {
    if delta == 0 {
        return Ok(());
    }
    let mut n = inode(tx, view, quota)?;
    let limit = n
        .quota_limit
        .ok_or_else(|| corrupt("membership refers to non-quota inode"))?;
    let used = u64::try_from(i128::from(n.quota_used) + delta)
        .map_err(|_| corrupt("quota usage overflow"))?;
    if used > limit {
        return Err(ArgosError::QuotaExceeded {
            inode: quota,
            used,
            limit,
        });
    }
    n.quota_used = used;
    set_inode(tx, view, n)
}
fn adjust_counts(
    tx: &mut Edit<'_>,
    view: &str,
    quota: u64,
    counts: &BTreeMap<u64, u64>,
    add: bool,
) -> Result<()> {
    let mut delta = 0i128;
    for (&file, &count) in counts {
        let previous = membership(tx, view, file, quota)?;
        let next = if add {
            previous.checked_add(count)
        } else {
            previous.checked_sub(count)
        }
        .ok_or_else(|| corrupt("quota membership count mismatch"))?;
        if (previous == 0) != (next == 0) {
            let size = i128::from(inode(tx, view, file)?.size);
            delta = delta
                .checked_add(if next == 0 { -size } else { size })
                .ok_or_else(|| corrupt("quota usage delta overflow"))?;
        }
        set_membership(tx, view, file, quota, next)?;
    }
    change_quota(tx, view, quota, delta)
}

pub(in crate::storage::raw::paged_metadata::objects) fn edge_change(
    tx: &mut Edit<'_>,
    view: &str,
    parent: u64,
    child: u64,
    add: bool,
) -> Result<()> {
    let roots = ancestors(tx, view, parent)?;
    if roots.is_empty() {
        return Ok(());
    }
    let counts = file_counts(tx, view, child)?;
    for root in roots {
        adjust_counts(tx, view, root, &counts, add)?;
    }
    Ok(())
}
pub(in crate::storage::raw::paged_metadata::objects) fn move_edge(
    tx: &mut Edit<'_>,
    view: &str,
    from: u64,
    to: u64,
    child: u64,
) -> Result<()> {
    if from == to {
        return Ok(());
    }
    let old = ancestors(tx, view, from)?;
    let new = ancestors(tx, view, to)?;
    if old == new {
        return Ok(());
    }
    let counts = file_counts(tx, view, child)?;
    for &root in old.difference(&new) {
        adjust_counts(tx, view, root, &counts, false)?;
    }
    for &root in new.difference(&old) {
        adjust_counts(tx, view, root, &counts, true)?;
    }
    Ok(())
}
pub(in crate::storage::raw::paged_metadata::objects) fn resize(
    tx: &mut Edit<'_>,
    view: &str,
    file: u64,
    old: u64,
    new: u64,
) -> Result<()> {
    if old == new {
        return Ok(());
    }
    let lower = NsKey::QuotaMember(file, 0);
    let upper = NsKey::QuotaMember(file, u64::MAX);
    let mut pending = tx.view(view)?.namespace.into_iter().collect::<Vec<_>>();
    let mut roots = Vec::new();
    while let Some(ptr) = pending.pop() {
        if ptr.max < lower || ptr.min > upper {
            continue;
        }
        match tx.ns_node(&ptr)?.body {
            NsBody::Branch(children) => pending.extend(children),
            NsBody::Leaf(entries) => {
                for (key, value) in entries {
                    if key < lower || key > upper {
                        continue;
                    }
                    match (key, value) {
                        (NsKey::QuotaMember(_, root), NsValue::QuotaMember(count)) if count > 0 => {
                            roots.push(root)
                        }
                        _ => return Err(corrupt("quota range type mismatch")),
                    }
                }
            }
        }
    }
    for root in roots {
        change_quota(tx, view, root, i128::from(new) - i128::from(old))?;
    }
    Ok(())
}

pub(in crate::storage::raw::paged_metadata::objects) fn set_limit(
    tx: &mut Edit<'_>,
    view: &str,
    dir: u64,
    limit: Option<u64>,
) -> Result<()> {
    let mut n = inode(tx, view, dir)?;
    if n.kind != NamespaceKind::Directory || n.links == 0 {
        return Err(ArgosError::NotDirectory(dir.to_string()));
    }
    match (n.quota_limit, limit) {
        (None, None) => return Ok(()),
        (Some(_), Some(limit)) => {
            if n.quota_used > limit {
                return Err(ArgosError::QuotaExceeded {
                    inode: dir,
                    used: n.quota_used,
                    limit,
                });
            }
        }
        (None, Some(limit)) => {
            let counts = file_counts(tx, view, dir)?;
            let mut used = 0u64;
            for (&file, &count) in &counts {
                if membership(tx, view, file, dir)? != 0 {
                    return Err(corrupt("unexpected quota membership"));
                }
                used = used
                    .checked_add(inode(tx, view, file)?.size)
                    .ok_or_else(|| corrupt("quota usage overflow"))?;
                set_membership(tx, view, file, dir, count)?;
            }
            if used > limit {
                return Err(ArgosError::QuotaExceeded {
                    inode: dir,
                    used,
                    limit,
                });
            }
            n.quota_used = used;
        }
        (Some(_), None) => {
            for (&file, &count) in &file_counts(tx, view, dir)? {
                if membership(tx, view, file, dir)? != count {
                    return Err(corrupt("quota membership mismatch during removal"));
                }
                set_membership(tx, view, file, dir, 0)?;
            }
            n.quota_used = 0;
        }
    }
    n.quota_limit = limit;
    n.ctime_ns = now_ns();
    set_inode(tx, view, n)
}

pub(in crate::storage::raw::paged_metadata::objects) fn audit(
    inodes: &BTreeMap<u64, NamespaceInode>,
    children: &BTreeMap<u64, Vec<u64>>,
    actual: &BTreeMap<(u64, u64), u64>,
) -> Result<()> {
    let mut expected = BTreeMap::<(u64, u64), u64>::new();
    for (&root, node) in inodes {
        let Some(limit) = node.quota_limit else {
            continue;
        };
        let mut used = 0u64;
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            let file = inodes
                .get(&id)
                .ok_or_else(|| corrupt("quota audit missing inode"))?;
            match file.kind {
                NamespaceKind::File => {
                    let count = expected.entry((id, root)).or_default();
                    if *count == 0 {
                        used = used
                            .checked_add(file.size)
                            .ok_or_else(|| corrupt("quota audit usage overflow"))?;
                    }
                    *count = count
                        .checked_add(1)
                        .ok_or_else(|| corrupt("quota audit membership overflow"))?;
                }
                NamespaceKind::Directory => {
                    pending.extend(children.get(&id).into_iter().flatten().copied())
                }
                _ => {}
            }
        }
        if used != node.quota_used || used > limit {
            return Err(corrupt("quota usage ledger mismatch"));
        }
    }
    if &expected != actual {
        return Err(corrupt("quota membership ledger mismatch"));
    }
    Ok(())
}

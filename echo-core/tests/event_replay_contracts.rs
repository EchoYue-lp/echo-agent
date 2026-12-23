//! 无存储的边界合同。事件内容和保存策略由使用方决定。
use echo_core::execution::replay::{
    JournalIdentity, ReplayCursor, StreamAddress, StreamError, StreamSnapshot, advance,
};

#[test]
fn address_is_canonical_and_cannot_move_between_scopes() -> Result<(), StreamError> {
    let address = StreamAddress::new("a:\"/界", "b:\n/1")?;
    let serialized = address.encode()?;
    assert_eq!(
        StreamAddress::decode(&serialized)?,
        ("a:\"/界".into(), "b:\n/1".into())
    );
    assert_eq!(
        address.require("other", "b:\n/1"),
        Err(StreamError::ForeignStream)
    );
    assert_eq!(
        address.require("a:\"/界", "other"),
        Err(StreamError::ForeignStream)
    );
    for bad in ["[]", "[\"a\",\"\"]", "[\"a\", \"b\"]", "[\"a\",\"b\",1]"] {
        assert_eq!(StreamAddress::decode(bad), Err(StreamError::Address));
    }
    Ok(())
}

#[test]
fn captured_writer_fails_after_recreation_or_any_stale_head() -> Result<(), StreamError> {
    let old = JournalIdentity::new();
    let new = JournalIdentity::new();
    old.require_current(Some(&old))?;
    assert_eq!(old.require_current(None), Err(StreamError::Generation));
    assert_eq!(
        old.require_current(Some(&new)),
        Err(StreamError::Generation)
    );
    assert_eq!(
        new.append_through(Some(old.as_str()), 4, Some(4), 2),
        Err(StreamError::Generation)
    );
    assert_eq!(
        new.append_through(Some(new.as_str()), 5, Some(4), 2),
        Err(StreamError::StaleHead {
            expected: 4,
            actual: 5
        })
    );
    assert_eq!(new.append_through(Some(new.as_str()), 5, Some(5), 2)?, 7);
    assert_eq!(
        new.append_through(None, u64::MAX - 1, None, 2),
        Err(StreamError::Overflow)
    );
    assert_eq!(advance(u64::MAX, 1), Err(StreamError::Overflow));
    Ok(())
}

#[test]
fn stale_generation_resets_without_confusing_retention_and_page_bounds() -> Result<(), StreamError>
{
    let id = JournalIdentity::new();
    let state = StreamSnapshot {
        identity: Some(id.clone()),
        head: 12,
        retained_floor: Some(6),
    };
    let window = state.select(
        Some(12),
        ReplayCursor::Bound {
            after: 12,
            generation: Some("old"),
        },
        3,
    )?;
    assert!(window.cursor_reset && window.truncated);
    assert_eq!(
        (window.after, window.through, window.retained_earliest),
        (9, 12, Some(6))
    );
    assert_eq!(window.verify([10, 11, 12])?, Some(10));
    for bad in [
        vec![10, 12],
        vec![11, 12],
        vec![10],
        vec![10, 10, 12],
        vec![10, 11, 12, 13],
    ] {
        assert_eq!(window.verify(bad), Err(StreamError::Gap));
    }
    let page = state.select(
        Some(12),
        ReplayCursor::Bound {
            after: 11,
            generation: Some(id.as_str()),
        },
        3,
    )?;
    assert!(!page.cursor_reset && !page.truncated);
    assert_eq!(page.verify([12])?, Some(12));
    let current = state.select(Some(12), ReplayCursor::Position(12), 1)?;
    assert_eq!(current.verify([])?, None);
    assert!(!current.truncated);
    assert_eq!(
        state.select(Some(13), ReplayCursor::Position(12), 1),
        Err(StreamError::BeyondHead { tail: 13, head: 12 })
    );
    assert_eq!(
        state.select(Some(11), ReplayCursor::Position(12), 1),
        Err(StreamError::Boundary)
    );
    assert_eq!(
        state.select(Some(12), ReplayCursor::Position(12), 0),
        Err(StreamError::EmptyLimit)
    );
    Ok(())
}

#[test]
fn empty_and_fully_pruned_windows_cannot_reuse_an_old_generation() -> Result<(), StreamError> {
    let empty = StreamSnapshot {
        identity: None,
        head: 0,
        retained_floor: None,
    };
    let page = empty.select(
        None,
        ReplayCursor::Bound {
            after: 9,
            generation: Some("old"),
        },
        2,
    )?;
    assert!(page.cursor_reset && !page.truncated);
    assert_eq!(page.verify([])?, None);
    assert_eq!(page.retained_earliest, None);
    let pruned = StreamSnapshot {
        identity: Some(JournalIdentity::new()),
        head: 9,
        retained_floor: None,
    };
    let page = pruned.select(None, ReplayCursor::Position(4), 5)?;
    assert_eq!(page.retained_earliest, Some(10));
    assert!(page.truncated);
    assert_eq!(page.verify([])?, None);
    let max = StreamSnapshot {
        head: u64::MAX,
        ..pruned
    };
    let page = max.select(None, ReplayCursor::Position(0), 1)?;
    assert!(page.truncated);
    assert_eq!(page.verify([])?, None);
    Ok(())
}

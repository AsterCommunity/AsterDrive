use super::{Frame, MAX_BACKGROUND_DEPTH, ensure_background_depth, take_next_child_frame};

#[test]
fn background_depth_accepts_exact_limit_and_rejects_limit_plus_one() {
    ensure_background_depth(MAX_BACKGROUND_DEPTH)
        .expect("background traversal should accept the exact depth limit");
    let error = ensure_background_depth(MAX_BACKGROUND_DEPTH + 1)
        .expect_err("background traversal should reject depth limit plus one");
    assert!(matches!(
        error,
        crate::errors::AsterError::OperationResourceLimitExceeded(_)
    ));
}

#[test]
fn child_page_out_of_bounds_is_an_error_instead_of_a_stalled_frame() {
    let mut frame = Frame {
        folder_id: 1,
        next_child_after: Some(2),
        child_page: vec![2],
        next_child_index: 1,
        next_file_after: None,
        entered: true,
        files_done: true,
        depth: 0,
    };

    let error = take_next_child_frame(&mut frame)
        .expect_err("an exhausted child page must not leave the traversal frame unchanged");
    assert!(error.message().contains("child page index"));
}

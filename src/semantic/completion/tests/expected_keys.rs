use super::*;
use crate::semantic::{Engine, index::CompletionRead};
use crate::telemetry::capture_completion_stats;
use crate::test_support::TestProject;

#[test]
fn completion_type_keys_keep_depth_and_only_normalize_outer_flags() {
    let project = TestProject::new();
    project.write("sample.go", "package sample\ntype Number int\n");
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go"], false),
    ));
    let cancelled = AtomicBool::new(false);
    let mut snapshot = engine.snapshot().with_completion_cancelled(&cancelled);
    let workspace = snapshot.workspace().unwrap();
    let package = workspace.package("example.test/sample").unwrap();
    let mut request = CompletionRead::new(None);
    let mut resolver = snapshot.completion_resolver(workspace, &mut request);
    let number = TypeIdentity::named(package, "Number");
    let container = |element| {
        TypeIdentity::new(
            package,
            TypeKind::Container(Box::new(Container::Slice(element)), None),
            0,
        )
    };
    let slice = container(number.clone());
    let mut decorated = slice.clone();
    decorated.addressable = true;
    decorated.type_expression = true;
    assert!(MemoType::normalized(&slice) == MemoType::normalized(&decorated));
    let mut child = number.clone();
    child.addressable = true;
    assert!(MemoType::normalized(&slice) != MemoType::normalized(&container(child)));

    let keys = ExpectedKeys::default();
    let (_, stats) = capture_completion_stats(|| {
        for ty in [&slice, &decorated] {
            assert_eq!(
                type_key(&mut resolver, &keys, ty, 14, None)
                    .unwrap()
                    .as_deref(),
                Some("[]example.test/sample:Number"),
            );
        }
        assert!(
            type_key(&mut resolver, &keys, &slice, 15, None)
                .unwrap()
                .is_none()
        );

        let memo = Rc::new(MemoType::normalized(&number));
        for _ in 0..2 {
            assert_eq!(
                keys.underlying_key(&mut resolver, &number, &memo)
                    .unwrap()
                    .as_deref(),
                Some("int"),
            );
        }
    });
    assert_eq!(stats.expected_weight.type_key_cache_hits, 1);
    assert_eq!(stats.expected_weight.underlying_key_cache_hits, 1);
    assert!(
        !keys
            .exact
            .borrow()
            .contains_key(&(1, Rc::new(MemoType::normalized(&slice))))
    );

    cancelled.store(true, Ordering::Relaxed);
    let pointer = TypeIdentity {
        pointers: 1,
        ..number
    };
    let memo = Rc::new(MemoType::normalized(&pointer));
    assert!(type_key(&mut resolver, &keys, &pointer, 0, Some(memo.clone())).is_err());
    assert!(!keys.exact.borrow().contains_key(&(16, memo)));
}

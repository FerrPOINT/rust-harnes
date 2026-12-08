//! Registry semantics: scopes, shadowing, RAII handles, inclusions,
//! restrictions, and composition failures.

mod common;

use std::sync::Arc;

use common::{ptr_eq_tool, tool};
use dsh_tools::{RegistryError, ToolRegistry, ToolRestriction, ToolSource};

#[test]
fn register_and_get_through_scope_chain() {
    let registry = ToolRegistry::new();
    let alpha = tool("alpha");
    let _handle = registry.register(None, alpha.clone()).unwrap();
    let scope = registry.new_scope(None).unwrap();
    let child = registry.new_scope(Some(scope)).unwrap();

    assert!(ptr_eq_tool(
        &registry.get("alpha", None).unwrap().unwrap(),
        &alpha
    ));
    assert!(ptr_eq_tool(
        &registry.get("alpha", Some(child)).unwrap().unwrap(),
        &alpha
    ));
    assert!(registry.get("missing", Some(child)).unwrap().is_none());
}

#[test]
fn duplicate_name_fails_in_the_same_scope_only() {
    let registry = ToolRegistry::new();
    let _global = registry.register(None, tool("alpha")).unwrap();
    let scope = registry.new_scope(None).unwrap();

    let error = registry.register(None, tool("alpha")).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("(for a per-agent variant, register through that agent's scope instead)"),
        "global duplicate message: {message}"
    );

    // Shadowing a global tool from a scope's own layer is allowed.
    let scoped = tool("alpha");
    let _scoped = registry.register(Some(scope), scoped.clone()).unwrap();
    assert!(ptr_eq_tool(
        &registry.get("alpha", Some(scope)).unwrap().unwrap(),
        &scoped
    ));

    let error = registry.register(Some(scope), tool("alpha")).unwrap_err();
    assert!(
        matches!(error, RegistryError::DuplicateName { .. }),
        "scoped duplicate: {error}"
    );
    assert!(
        error.to_string().contains(&format!("in {scope}")),
        "scoped duplicate message: {error}"
    );
}

#[test]
fn registration_handle_removes_exactly_its_registration() {
    let registry = ToolRegistry::new();
    let handle = registry.register(None, tool("alpha")).unwrap();
    assert!(registry.get("alpha", None).unwrap().is_some());

    drop(handle);
    assert!(registry.get("alpha", None).unwrap().is_none());

    // Explicit unregister has the same effect and is idempotent-safe.
    let handle = registry.register(None, tool("beta")).unwrap();
    handle.unregister();
    assert!(registry.get("beta", None).unwrap().is_none());
}

#[test]
fn nearer_scope_shadows_ancestor_and_sibling_is_unaffected() {
    let registry = ToolRegistry::new();
    let _global = registry.register(None, tool("shared")).unwrap();
    let parent = registry.new_scope(None).unwrap();
    let child_a = registry.new_scope(Some(parent)).unwrap();
    let child_b = registry.new_scope(Some(parent)).unwrap();

    let own = tool("shared");
    let _own = registry.register(Some(child_a), own.clone()).unwrap();
    let _only_a = registry.register(Some(child_a), tool("only_a")).unwrap();

    assert!(ptr_eq_tool(
        &registry.get("shared", Some(child_a)).unwrap().unwrap(),
        &own
    ));
    assert_eq!(
        registry
            .get("shared", Some(child_b))
            .unwrap()
            .unwrap()
            .name(),
        "shared"
    );
    assert!(!ptr_eq_tool(
        &registry.get("shared", Some(child_b)).unwrap().unwrap(),
        &own
    ));
    assert!(registry.get("only_a", Some(child_b)).unwrap().is_none());
    assert!(registry.get("only_a", None).unwrap().is_none());
}

#[test]
fn empty_scoped_layer_is_reclaimed() {
    let registry = ToolRegistry::new();
    let scope = registry.new_scope(None).unwrap();
    let handle = registry.register(Some(scope), tool("alpha")).unwrap();
    drop(handle);
    // The layer is gone; the scope still resolves through the global layer.
    assert!(registry.get("alpha", Some(scope)).unwrap().is_none());
}

#[test]
fn restriction_filters_only_inherited_tools() {
    let registry = ToolRegistry::new();
    let _a = registry.register(None, tool("a")).unwrap();
    let _b = registry.register(None, tool("b")).unwrap();
    let _c = registry.register(None, tool("c")).unwrap();
    let scope = registry.new_scope(None).unwrap();
    let _own = registry.register(Some(scope), tool("own")).unwrap();

    let _filter = registry
        .restrict(
            scope,
            ToolRestriction {
                allow: Some(vec!["a".to_string()]),
                deny: None,
            },
        )
        .unwrap();

    let visible: Vec<_> = registry
        .get_all(Some(scope))
        .unwrap()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(visible, ["a", "own"]);
    // The unscoped view is unaffected.
    assert_eq!(registry.get_all(None).unwrap().len(), 3);
}

#[test]
fn restrictions_intersect_across_the_chain() {
    let registry = ToolRegistry::new();
    let _a = registry.register(None, tool("a")).unwrap();
    let _b = registry.register(None, tool("b")).unwrap();
    let _c = registry.register(None, tool("c")).unwrap();
    let parent = registry.new_scope(None).unwrap();
    let child = registry.new_scope(Some(parent)).unwrap();

    let _deny_b = registry
        .restrict(
            parent,
            ToolRestriction {
                allow: None,
                deny: Some(vec!["b".to_string()]),
            },
        )
        .unwrap();
    let _allow_ab = registry
        .restrict(
            child,
            ToolRestriction {
                allow: Some(vec!["a".to_string(), "b".to_string()]),
                deny: None,
            },
        )
        .unwrap();

    let visible: Vec<_> = registry
        .get_all(Some(child))
        .unwrap()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    // `b` is denied by the parent even though the child allows it.
    assert_eq!(visible, ["a"]);
}

#[test]
fn restrict_rejects_empty_filter_reserved_and_unknown_names() {
    let registry = ToolRegistry::new();
    let _a = registry.register(None, tool("a")).unwrap();
    let scope = registry.new_scope(None).unwrap();

    let error = registry
        .restrict(scope, ToolRestriction::default())
        .unwrap_err();
    assert!(matches!(error, RegistryError::EmptyRestriction));

    let error = registry
        .restrict(
            scope,
            ToolRestriction {
                allow: None,
                deny: Some(vec!["run_code".to_string()]),
            },
        )
        .unwrap_err();
    assert!(matches!(error, RegistryError::ReservedName { .. }));

    let error = registry
        .restrict(
            scope,
            ToolRestriction {
                allow: Some(vec!["a".to_string(), "missing".to_string()]),
                deny: None,
            },
        )
        .unwrap_err();
    match error {
        RegistryError::UnknownRestrictionNames { names, known } => {
            assert_eq!(names, ["missing"]);
            assert_eq!(known, ["a"]);
        }
        other => panic!("expected UnknownRestrictionNames, got {other}"),
    }
}

#[test]
fn register_rejects_reserved_and_empty_names() {
    let registry = ToolRegistry::new();
    let error = registry.register(None, tool("run_code")).unwrap_err();
    assert!(matches!(error, RegistryError::ReservedName { .. }));

    let error = registry.register(None, tool("")).unwrap_err();
    assert!(matches!(error, RegistryError::InvalidDefinition { .. }));
}

#[test]
fn inclusion_reads_the_source_live() {
    let source = ToolRegistry::new();
    let registry = ToolRegistry::new();
    let include = registry
        .include(None, Arc::new(source.clone()) as Arc<dyn ToolSource>)
        .unwrap();

    // Entries added to the source after the inclusion are visible.
    let _alpha = source.register(None, tool("alpha")).unwrap();
    assert!(registry.get("alpha", None).unwrap().is_some());

    // Dropping the inclusion removes what the source offered.
    drop(include);
    assert!(registry.get("alpha", None).unwrap().is_none());
}

#[test]
fn inclusion_cycles_fail_loudly() {
    let first = ToolRegistry::new();
    let second = ToolRegistry::new();

    let error = first
        .include(None, Arc::new(first.clone()) as Arc<dyn ToolSource>)
        .unwrap_err();
    assert!(
        matches!(error, RegistryError::InvalidToolComposition(_)),
        "self inclusion: {error}"
    );
    assert!(error.to_string().contains("inclusion cycle"), "{error}");

    let _include = first
        .include(None, Arc::new(second.clone()) as Arc<dyn ToolSource>)
        .unwrap();
    let error = second
        .include(None, Arc::new(first.clone()) as Arc<dyn ToolSource>)
        .unwrap_err();
    assert!(error.to_string().contains("inclusion cycle"), "{error}");
}

#[test]
fn conflicting_inclusion_fails_at_include_time() {
    let source = ToolRegistry::new();
    let _alpha = source.register(None, tool("alpha")).unwrap();
    let registry = ToolRegistry::new();
    let _own = registry.register(None, tool("alpha")).unwrap();

    let error = registry
        .include(None, Arc::new(source) as Arc<dyn ToolSource>)
        .unwrap_err();
    let message = error.to_string();
    assert!(
        matches!(error, RegistryError::InvalidToolComposition(_)),
        "{message}"
    );
    assert!(message.contains("several definitions"), "{message}");
    assert!(message.contains("alpha tool"), "{message}");
}

#[test]
fn register_fails_against_a_conflicting_live_inclusion() {
    let source = ToolRegistry::new();
    let registry = ToolRegistry::new();
    let _include = registry
        .include(None, Arc::new(source.clone()) as Arc<dyn ToolSource>)
        .unwrap();
    let _alpha = source.register(None, tool("alpha")).unwrap();

    let error = registry.register(None, tool("alpha")).unwrap_err();
    assert!(
        matches!(error, RegistryError::InvalidToolComposition(_)),
        "{error}"
    );
}

#[test]
fn ambiguity_appearing_after_registration_fails_the_lookup() {
    let source = ToolRegistry::new();
    let registry = ToolRegistry::new();
    let _include = registry
        .include(None, Arc::new(source.clone()) as Arc<dyn ToolSource>)
        .unwrap();
    let _own = registry.register(None, tool("alpha")).unwrap();
    // The source gains a conflicting definition only now: the registration
    // order was valid, but the deciding place now offers two definitions.
    let _alpha = source.register(None, tool("alpha")).unwrap();

    let error = match registry.get("alpha", None) {
        Ok(_) => panic!("expected a composition failure"),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(
        matches!(error, RegistryError::InvalidToolComposition(_)),
        "{message}"
    );
    assert!(message.contains("\"alpha\""), "{message}");
    assert!(message.contains("described as"), "{message}");

    let error = match registry.get_all(None) {
        Ok(_) => panic!("expected a composition failure"),
        Err(error) => error,
    };
    assert!(matches!(error, RegistryError::InvalidToolComposition(_)));
}

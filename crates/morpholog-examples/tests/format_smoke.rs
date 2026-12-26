//! Each example's pretty-printer output starts sensibly, and parses back
//! to the very same programme.

mod common;

use common::all_programs;
use morpholog_core::format::{canonical_hash, format_program};
use morpholog_surface::parse_program;

#[test]
fn every_program_pretty_prints_with_header_and_recognisable_content() {
    for p in all_programs() {
        let s = format_program(&p);
        assert!(
            s.starts_with(&format!("program {}", p.name)),
            "expected program header for {}; got:\n{}",
            p.name,
            s
        );
        // Each programme has at least one transformation; the
        // rendering must include the `transformation` keyword.
        if !p.transformations.is_empty() {
            assert!(
                s.contains("transformation "),
                "expected `transformation` keyword in render of {}",
                p.name
            );
        }
        // If authored invariants exist, the keyword appears. A generated
        // one renders as the `unique by` clause it came from.
        if p.invariants
            .iter()
            .any(|i| i.origin == morpholog_core::InvariantOrigin::Authored)
        {
            assert!(
                s.contains("invariant "),
                "expected `invariant` keyword in render of {}",
                p.name
            );
        }
        // If derived claims exist, the keyword appears.
        if !p.derived_claims.is_empty() {
            assert!(
                s.contains("derived "),
                "expected `derived` keyword in render of {}",
                p.name
            );
        }
    }
}

#[test]
fn every_program_survives_format_and_reparse_with_its_hash() {
    for p in all_programs() {
        let text = format_program(&p);
        let again = parse_program(&text).unwrap_or_else(|e| panic!("{}: {e:?}\n{text}", p.name));
        assert_eq!(canonical_hash(&again), canonical_hash(&p), "{}", p.name);
    }
}

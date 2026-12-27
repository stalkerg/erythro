use std::collections::BTreeMap;
use std::fmt::{self, Write};

use erythro_protocol::*;
use serde_json::{Value, json};

use super::sparse;

fn crate_ids(crates: &[DocCrateInfo]) -> Vec<String> {
    crates
        .iter()
        .map(|c| format!("{}@{}", c.name, c.version))
        .collect()
}

fn routes(entries: &[CapabilityEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| {
            let mcp = entry
                .mcp_tool
                .as_ref()
                .map(|tool| format!(" / {tool}"))
                .unwrap_or_default();
            format!("{}{mcp}: {}", entry.cli, entry.summary)
        })
        .collect()
}

// The protocol always includes a server version, even on Rust-only requests.
fn self_version(r: &DocsCapabilitiesResponse) -> Option<&str> {
    let rust_only = r.rust.is_some()
        && r.capabilities.is_empty()
        && r.verdict_rules.is_empty()
        && r.host_tools.is_empty();
    (!rust_only).then_some(&r.erythro_version)
}

pub(super) fn capabilities(r: DocsCapabilitiesResponse) -> Value {
    let tools: BTreeMap<_, _> = r
        .host_tools
        .iter()
        .map(|t| (&t.name, t.available))
        .collect();
    let rust = r.rust.as_ref().map(|rust| sparse(json!({
        "rustc":rust.rustc_version, "host":rust.host, "editions":rust.editions,
        "msrv":rust.msrv, "features":rust.language_features,
        "rust_src":rust.rust_src_available, "rust_src_hint":rust.rust_src_hint,
        "workspace":crate_ids(&rust.workspace_crates), "deps":crate_ids(&rust.direct_dependencies)
    })));
    sparse(json!({
        "rev":r.revision_id, "trusted":r.trusted, "erythro":self_version(&r),
        "capabilities":routes(&r.capabilities), "verdict_rules":r.verdict_rules,
        "tools":tools, "rust":rust
    }))
}

pub(super) fn crates(r: DocsCratesResponse) -> Value {
    sparse(json!({
        "rev":r.revision_id, "workspace":crate_ids(&r.workspace),
        "deps":crate_ids(&r.dependencies), "std":crate_ids(&r.stdlib),
        "rust_src":r.rust_src_available, "rust_src_hint":r.rust_src_hint
    }))
}

fn with_summary(mut label: String, summary: Option<&str>) -> String {
    if let Some(summary) = summary.filter(|s| !s.is_empty()) {
        label.push_str(" — ");
        label.push_str(summary);
    }
    label
}

fn children(item: &DocItemDetail) -> Vec<String> {
    item.children
        .iter()
        .map(|child| {
            let label = child
                .signature
                .clone()
                .unwrap_or_else(|| format!("{:?} {}", child.kind, child.name));
            with_summary(label, child.summary.as_deref())
        })
        .collect()
}

fn methods(item: &DocItemDetail) -> Vec<String> {
    item.methods
        .iter()
        .map(|m| with_summary(m.signature.clone(), m.summary.as_deref()))
        .collect()
}

fn doc_text(item: &DocItemDetail) -> Option<&str> {
    item.docs
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(item.summary.as_deref())
}

pub(super) fn item(r: DocsItemResponse) -> Value {
    let mut out = if let Some(i) = r.item {
        json!({
            "kind":i.kind, "path":i.path, "crate":format!("{}@{}", i.crate_name, i.crate_version),
            "origin":i.origin, "sig":i.signature, "at":i.source, "docs":doc_text(&i),
            "children":children(&i), "methods":methods(&i), "impls":i.trait_impls,
            "truncated":i.truncated.then_some(true)
        })
    } else {
        json!({})
    };
    out["rev"] = json!(r.revision_id);
    out["found"] = json!(r.found);
    out["suggestions"] = json!(r.suggestions);
    out["note"] = json!(r.note);
    sparse(out)
}

pub(super) fn search(r: DocsSearchResponse) -> Value {
    let hits: Vec<_> = r.hits.iter().map(|h| sparse(json!({
        "kind":h.kind, "path":h.path, "crate":format!("{}@{}", h.crate_name, h.crate_version),
        "origin":h.origin, "sig":h.signature, "summary":h.summary, "at":h.source, "in":h.matched_in
    }))).collect();
    let mut out = json!({"rev":r.revision_id, "query":r.query, "hits":hits});
    if let Some(note) = r.note {
        out["note"] = json!(note);
    }
    out
}

fn section(text: &mut String, title: &str, lines: &[String]) -> fmt::Result {
    if !lines.is_empty() {
        writeln!(text, "\n{title}:")?;
        for line in lines {
            writeln!(text, "  {line}")?;
        }
    }
    Ok(())
}

fn rust_src(text: &mut String, available: bool, hint: Option<&str>) -> fmt::Result {
    let status = if available {
        "available"
    } else {
        "unavailable"
    };
    writeln!(
        text,
        "{}",
        with_summary(format!("rust-src: {status}"), hint)
    )
}

pub(super) fn pretty_capabilities(text: &mut String, r: DocsCapabilitiesResponse) -> fmt::Result {
    if let Some(version) = self_version(&r) {
        write!(text, "erythro {version} · ")?;
    }
    writeln!(text, "Revision {} (trusted: {})", r.revision_id, r.trusted)?;
    section(text, "Capabilities", &routes(&r.capabilities))?;
    section(text, "Verdict rules", &r.verdict_rules)?;
    if !r.host_tools.is_empty() {
        writeln!(text, "\nHost tools:")?;
        for tool in r.host_tools {
            let status = if tool.available {
                "available"
            } else {
                "missing"
            };
            writeln!(
                text,
                "  {}",
                with_summary(format!("{}: {status}", tool.name), tool.detail.as_deref())
            )?;
        }
    }
    if let Some(rust) = r.rust {
        writeln!(
            text,
            "\nRust: {}",
            rust.rustc_version.as_deref().unwrap_or("toolchain unknown")
        )?;
        if let Some(host) = rust.host {
            writeln!(text, "Host: {host}")?;
        }
        if let Some(sysroot) = rust.sysroot {
            writeln!(text, "Sysroot: {}", sysroot.display())?;
        }
        if !rust.editions.is_empty() {
            writeln!(text, "Editions: {}", rust.editions.join(", "))?;
        }
        if let Some(msrv) = rust.msrv {
            writeln!(text, "MSRV: {msrv}")?;
        }
        rust_src(text, rust.rust_src_available, rust.rust_src_hint.as_deref())?;
        section(text, "Language features", &rust.language_features)?;
        section(text, "Workspace", &crate_ids(&rust.workspace_crates))?;
        section(
            text,
            "Direct dependencies",
            &crate_ids(&rust.direct_dependencies),
        )?;
    }
    Ok(())
}

pub(super) fn pretty_crates(text: &mut String, r: DocsCratesResponse) -> fmt::Result {
    writeln!(text, "Crates @ {}", r.revision_id)?;
    rust_src(text, r.rust_src_available, r.rust_src_hint.as_deref())?;
    for (group, crates) in [
        ("Workspace", r.workspace),
        ("Dependencies", r.dependencies),
        ("Standard library", r.stdlib),
    ] {
        if crates.is_empty() {
            continue;
        }
        writeln!(text, "\n{group} ({}):", crates.len())?;
        for c in crates {
            let mut label = format!("{}@{}", c.name, c.version);
            if let Some(edition) = c.edition {
                write!(label, " (edition {edition})")?;
            }
            if !c.features.is_empty() {
                write!(label, " [{}]", c.features.join(", "))?;
            }
            writeln!(text, "  {}", with_summary(label, c.summary.as_deref()))?;
        }
    }
    Ok(())
}

pub(super) fn pretty_item(text: &mut String, r: DocsItemResponse) -> fmt::Result {
    if let Some(i) = r.item {
        writeln!(
            text,
            "{:?} {} ({}@{}, {:?})",
            i.kind, i.path, i.crate_name, i.crate_version, i.origin
        )?;
        if let Some(source) = &i.source {
            writeln!(text, "{source}")?;
        }
        if let Some(sig) = &i.signature {
            writeln!(text, "\n{sig}")?;
        }
        if let Some(docs) = doc_text(&i) {
            writeln!(text, "\n{docs}")?;
        }
        section(text, "Children", &children(&i))?;
        section(text, "Methods", &methods(&i))?;
        section(text, "Trait implementations", &i.trait_impls)?;
        if i.truncated {
            writeln!(
                text,
                "\nTruncated. Increase --max-children or use --full for full doc comments."
            )?;
        }
    } else {
        writeln!(text, "Item not found.")?;
    }
    section(text, "Suggestions", &r.suggestions)?;
    if let Some(note) = r.note {
        writeln!(text, "Note: {note}")?;
    }
    Ok(())
}

pub(super) fn pretty_search(text: &mut String, r: DocsSearchResponse) -> fmt::Result {
    writeln!(text, "Results for {:?} ({}):", r.query, r.hits.len())?;
    for h in r.hits {
        writeln!(
            text,
            "  {:?} {} ({}@{}, matched in {})",
            h.kind, h.path, h.crate_name, h.crate_version, h.matched_in
        )?;
        for detail in [h.signature, h.summary, h.source].into_iter().flatten() {
            writeln!(text, "    {detail}")?;
        }
    }
    if let Some(note) = r.note {
        writeln!(text, "Note: {note}")?;
    }
    Ok(())
}

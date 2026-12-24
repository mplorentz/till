//! The one reader of a Camofox accessibility snapshot (ADR 0010, second
//! amendment).
//!
//! Progressive payment providers mount their billing-postcode input **after**
//! the card number is typed — Square's single-card element adds
//! `textbox "Postcode" [e31]` only once a Luhn-valid PAN is complete — so an
//! agent cannot address that field at request time (snapshot refs exist only
//! for what exists). The fill engine takes its own snapshot after the declared
//! pass and uses this parser to find the ref.
//!
//! # Privacy: the snapshot text is radioactive
//!
//! Camofox renders input values verbatim in the aria tree, and a progressive
//! provider also renders the formatted PAN as **static text**: the live Square
//! build produces `- text: <the real PAN>` after the fill. That is why
//!
//! * this module returns **refs only** — never a name, a value or any slice of
//!   the snapshot text — so nothing downstream can persist or print it;
//! * it has no `Debug`/`Display` for the snapshot (it takes `&str` and the
//!   caller drops the buffer immediately);
//! * the caller in [`crate::fill`] is the only code that ever holds the text,
//!   and the client method that fetches it is `pub(crate)`.
//!
//! AGENTS.md rule 1 and US-14: no a11y text is logged, stored or committed.
//!
//! # Matching (the converged design, 2026-12-21)
//!
//! * **Iframe-scoped by section membership, never by frame name.** A main-frame
//!   `textbox "Postcode"` (the "enter your ZIP" promo shape) can never match;
//!   the frame's own aria name (`single-card-<hex>`) regenerates on every load
//!   and is never consulted.
//! * **Name is exactly `Postcode`**, case-insensitive and trimmed — Square's
//!   verbatim accessible name. `ZIP`, `Billing ZIP code` and placeholder-only
//!   text do not match.
//! * **Every match is returned**, in snapshot (DOM) order: a progressive
//!   provider may mount more than one postcode-named input, and the value is
//!   the card's billing postcode, which is the AVS-correct zip for whichever
//!   field belongs to the card (operator decision at the plan gate,
//!   2026-12-21).

/// The accessible name a progressive provider gives its billing-postcode
/// input, matched case-insensitively against the trimmed name.
pub(crate) const POSTCODE_ACCESSIBLE_NAME: &str = "postcode";

/// Every ref of a textbox whose accessible name is exactly `Postcode` and that
/// lives inside an `iframe` section of `snapshot`.
///
/// Returns refs only, in snapshot order; an empty vector means "no match", which
/// the fill engine treats as a best-effort miss and proceeds past (the submit
/// click's own validation is the judge).
pub(crate) fn find_postcode_refs(snapshot: &str) -> Vec<String> {
    let mut refs = Vec::new();
    // Indent level of every `iframe` node we are currently inside. A line at
    // the same or a shallower indent closes the sections above it.
    let mut frames: Vec<usize> = Vec::new();

    for line in snapshot.lines() {
        let line = line.trim_end();
        let indent = line.len() - line.trim_start_matches(' ').len();
        let Some(body) = line.trim_start().strip_prefix("- ") else {
            continue;
        };
        let body = body.trim_end();

        while frames.last().is_some_and(|depth| *depth >= indent) {
            frames.pop();
        }

        let (role, rest) = split_role(body);
        if role == "iframe" {
            frames.push(indent);
            continue;
        }
        // Only textboxes inside a frame section qualify — and `text:` nodes,
        // `button`s and the rest never do, whatever their name.
        if role != "textbox" || frames.is_empty() {
            continue;
        }
        let Some(name) = quoted_name(rest) else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case(POSTCODE_ACCESSIBLE_NAME) {
            continue;
        }
        if let Some(r#ref) = bracketed_ref(rest) {
            refs.push(r#ref);
        }
    }

    refs
}

/// Split `role rest-of-line` after the first space.
fn split_role(body: &str) -> (&str, &str) {
    match body.find(' ') {
        Some(index) => (&body[..index], &body[index + 1..]),
        None => (body, ""),
    }
}

/// The quoted portion of a snapshot line: `textbox "Postcode" [e31]` → `Postcode`.
fn quoted_name(rest: &str) -> Option<&str> {
    let open = rest.find('"')?;
    let after = &rest[open + 1..];
    let close = after.find('"')?;
    Some(&after[..close])
}

/// The trailing `[e31]` label, if the line carries one. A line may also carry a
/// value after the ref (`textbox "Card number" [e1]: <value>`), which is
/// ignored — only the label is ever copied out.
fn bracketed_ref(rest: &str) -> Option<String> {
    let open = rest.rfind('[')?;
    let close = rest[open..].find(']')? + open;
    let r#ref = rest[open + 1..close].trim();
    if r#ref.is_empty() {
        return None;
    }
    Some(r#ref.to_string())
}

#[cfg(test)]
mod tests {
    use super::find_postcode_refs;

    /// Synthetic card digits are built at runtime, never written in source
    /// (`script/no-card-digits`, US-14).
    fn sentinel() -> String {
        "4".repeat(16)
    }

    /// The live build's shape (bead till-gbk ground truth): the postcode
    /// textbox is mounted inside the single-card iframe, after the PAN.
    fn live_shape_snapshot() -> String {
        format!(
            "- iframe \"single-card-21350715-3824-a3d3-cf94\":\n  \
             - status: Enter the expiration date\n  \
             - textbox \"Card number\" [e28]\n  \
             - text: {}\n  \
             - img \"Visa\"\n  \
             - textbox \"MM/YY\" [e29]\n  \
             - textbox \"CVV\" [e30]\n  \
             - textbox \"Postcode\" [e31]",
            sentinel()
        )
    }

    #[test]
    fn collects_every_postcode_textbox_inside_iframe_sections() {
        let snapshot = "- iframe \"single-card-a\":\n  \
             - textbox \"Card number\" [e1]\n  \
             - textbox \"Postcode\" [e9]\n\
             - iframe \"single-card-b\":\n  \
             - textbox \"Postcode\" [e31]\n";
        assert_eq!(
            find_postcode_refs(snapshot),
            vec!["e9".to_string(), "e31".to_string()],
            "every iframe-scoped match is filled, in snapshot order"
        );
    }

    #[test]
    fn finds_the_postcode_in_the_live_snapshot_shape() {
        assert_eq!(
            find_postcode_refs(&live_shape_snapshot()),
            vec!["e31".to_string()],
            "Square's verbatim line matches"
        );
    }

    #[test]
    fn ignores_main_frame_and_wrongly_named_textboxes() {
        // A main-frame promo field ("enter your ZIP") is not in a frame
        // section, so it can never receive the vaulted billing postcode.
        let main_frame = "- textbox \"Postcode\" [e1]";
        assert!(find_postcode_refs(main_frame).is_empty());

        for name in [
            "ZIP",
            "Billing ZIP code",
            "Postcode (billing)",
            "postcode extra",
        ] {
            let snapshot = format!("- iframe \"provider\":\n  - textbox \"{name}\" [e7]");
            assert!(
                find_postcode_refs(&snapshot).is_empty(),
                "{name} is not Square's accessible name"
            );
        }
    }

    #[test]
    fn matches_trimmed_and_case_insensitive_names_only() {
        let padded = "- iframe \"provider\":\n  - textbox \"  postcode \" [e3]";
        assert_eq!(find_postcode_refs(padded), vec!["e3".to_string()]);
        let cased = "- iframe \"provider\":\n  - textbox \"PostCode\" [e4]";
        assert_eq!(find_postcode_refs(cased), vec!["e4".to_string()]);
    }

    #[test]
    fn never_matches_text_nodes_or_non_textbox_roles() {
        let snapshot = format!(
            "- iframe \"provider\":\n  \
             - text: {}\n  \
             - button \"Postcode\" [e7]\n  \
             - img \"Postcode\" [e8]\n  \
             - status: Postcode\n",
            sentinel()
        );
        assert!(
            find_postcode_refs(&snapshot).is_empty(),
            "only textbox nodes can match"
        );
    }

    #[test]
    fn returns_only_refs_never_snapshot_text() {
        let refs = find_postcode_refs(&live_shape_snapshot());
        assert_eq!(refs, vec!["e31".to_string()]);
        for r#ref in refs {
            assert!(
                !r#ref.contains(&sentinel()) && r#ref.chars().all(|c| c.is_ascii_alphanumeric()),
                "a returned ref can never carry snapshot text"
            );
        }
    }
}

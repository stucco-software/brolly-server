//! Choosing a read's representation (stage 4b, H4).
//!
//! Only the LDP read path asks this. `syntax::negotiate` and its other
//! callers — the profile, the storage description — are unchanged.

use brolly_domain::syntax::{self, WriteFormat};

/// What a read answers with. `Json` is a faithful resource's JSON; a resource
/// with none answers what `syntax::negotiate` picks instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Representation {
    Rdf(WriteFormat),
    Json,
}

/// JSON only when `application/json` is in `Accept` with a `q` strictly
/// greater than the best RDF match, `*/*` counting as an RDF match (for
/// Turtle). `application/json` alone is JSON; axios's default
/// `application/json, text/plain, */*` stays Turtle.
pub fn representation(accept: Option<&str>) -> Representation {
    let Some(header) = accept else {
        return Representation::Rdf(WriteFormat::Turtle);
    };
    let (mut json, mut rdf) = (0.0_f32, 0.0_f32);
    for part in header.split(',') {
        let q = syntax::quality(part);
        match syntax::media_type_of(part) {
            "application/json" => json = json.max(q),
            "text/turtle"
            | "application/x-turtle"
            | "application/n-triples"
            | "application/n-quads"
            | "application/trig"
            | "application/ld+json"
            | "application/rdf+xml"
            | "*/*" => rdf = rdf.max(q),
            _ => {}
        }
    }
    if json > rdf {
        Representation::Json
    } else {
        Representation::Rdf(syntax::negotiate(accept))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Representation::{Json, Rdf};

    #[test]
    fn json_only_when_strictly_preferred_over_every_rdf_match() {
        for (accept, expected) in [
            (None, Rdf(WriteFormat::Turtle)),
            (Some("*/*"), Rdf(WriteFormat::Turtle)),
            (Some("application/json"), Json),
            // axios's default: */* ties JSON, so Turtle, as it always was.
            (
                Some("application/json, text/plain, */*"),
                Rdf(WriteFormat::Turtle),
            ),
            (
                Some("application/json;q=0.5, text/turtle"),
                Rdf(WriteFormat::Turtle),
            ),
            (Some("application/json, text/turtle;q=0.9"), Json),
            (
                Some("application/json;q=0.9, application/ld+json"),
                Rdf(WriteFormat::JsonLd),
            ),
            (Some("application/json;q=0"), Rdf(WriteFormat::Turtle)),
            (Some("text/plain"), Rdf(WriteFormat::Turtle)),
        ] {
            assert_eq!(representation(accept), expected, "{accept:?}");
        }
    }
}

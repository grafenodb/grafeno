//! Ingested documents are found by the numbered parts they cite ("artículo
//! 4" finds "Art. 4"), and the first document of an empty namespace sets
//! its language.

use grafeno::{Grafeno, Language, NewNode};
use grafeno_memory::{NewDocument, RecallQuery, ingest_document, recall};

/// A law of a few articles: every one says "Asamblea", most hold numbers,
/// and one cites another by number.
fn law() -> String {
    let mut text =
        String::from("# Ley de la Asamblea\n\n## Capítulo I. Disposiciones generales\n\n");
    let titles = [
        "Objeto",
        "Función",
        "Naturaleza",
        "Conformación",
        "Sede",
        "Órganos",
        "Pleno",
        "Decisiones del Pleno",
    ];
    for (index, title) in titles.iter().enumerate() {
        let number = index + 1;
        text.push_str(&format!(
            "#### Art. {number}.- {title}\n\nLa Asamblea Nacional regula lo que dice este artículo \
             sobre {title}, en 4 incisos, de acuerdo con la ley y con los {number} reglamentos que la \
             desarrollan para las y los asambleístas.\n\n"
        ));
    }
    text.push_str(
        "## Capítulo II. De la sede\n\n#### Art. 9.- Reuniones\n\nSe aplica lo previsto en el \
         artículo 5 para las reuniones fuera de la sede, que son de 4 tipos.\n\n",
    );
    text
}

fn first_part(db: &Grafeno, ns: &str, question: &str) -> String {
    let read = db.begin_read().unwrap();
    let found = recall(&read, ns, &RecallQuery::new().text(question).limit(3)).unwrap();
    let text = read.text(ns, found[0].node.id).unwrap().unwrap_or_default();
    text.lines().next().unwrap_or_default().to_owned()
}

#[test]
fn an_article_is_found_by_its_number_in_any_wording() {
    let db = Grafeno::in_memory().unwrap();
    db.write(|tx| {
        tx.create_namespace("ley", None)?;
        ingest_document(
            tx,
            "ley",
            NewDocument {
                content: law(),
                source: Some("ley.md".into()),
                ..NewDocument::default()
            },
        )?;
        Ok(())
    })
    .unwrap();
    for question in ["¿Qué dice el artículo 4?", "Art. 4", "articulo 4 de la ley"] {
        let part = first_part(&db, "ley", question);
        assert!(
            part.ends_with("Art. 4.- Conformación"),
            "{question}: {part}"
        );
    }
    // The article that cites another by number comes up for it too.
    let read = db.begin_read().unwrap();
    let found = recall(
        &read,
        "ley",
        &RecallQuery::new().text("artículo 5").limit(3),
    )
    .unwrap();
    let parts: Vec<String> = found
        .iter()
        .map(|hit| read.text("ley", hit.node.id).unwrap().unwrap_or_default())
        .map(|text| text.lines().next().unwrap_or_default().to_owned())
        .collect();
    assert!(
        parts.iter().any(|part| part.ends_with("Art. 5.- Sede")),
        "{parts:?}"
    );
    assert!(
        parts
            .iter()
            .any(|part| part.ends_with("Art. 9.- Reuniones")),
        "{parts:?}"
    );
    // Chapters by their Roman numeral or their number.
    assert!(first_part(&db, "ley", "capítulo 2").contains("Capítulo II"));
}

#[test]
fn the_first_document_of_an_empty_namespace_sets_its_language() {
    let db = Grafeno::in_memory().unwrap();
    db.write(|tx| {
        tx.create_namespace("ley", None)?;
        tx.create_namespace("notas", None)?;
        tx.create_node("notas", NewNode::new("Memory").text("an earlier note"))?;
        for ns in ["ley", "notas"] {
            ingest_document(
                tx,
                ns,
                NewDocument {
                    content: law(),
                    ..NewDocument::default()
                },
            )?;
        }
        Ok(())
    })
    .unwrap();
    let read = db.begin_read().unwrap();
    assert_eq!(
        read.namespace("ley").unwrap().unwrap().language,
        Some(Language::Spanish)
    );
    // A namespace that held something keeps what it had.
    assert_eq!(read.namespace("notas").unwrap().unwrap().language, None);
    drop(read);
    // Words are found in their other forms: "reuniones" for "reunión".
    assert!(first_part(&db, "ley", "reunión fuera de la sede").ends_with("Art. 9.- Reuniones"));
}

#[test]
fn a_named_part_is_not_outvoted_by_the_vectors() {
    let db = Grafeno::in_memory().unwrap();
    db.write(|tx| {
        tx.create_namespace("ley", None)?;
        ingest_document(
            tx,
            "ley",
            NewDocument {
                content: law(),
                ..NewDocument::default()
            },
        )?;
        Ok(())
    })
    .unwrap();
    // Every part gets a vector; Art. 7's is the question's own.
    let read = db.begin_read().unwrap();
    let parts: Vec<(grafeno::NodeId, bool)> = read
        .nodes_with_label("ley", "Chunk")
        .unwrap()
        .into_iter()
        .map(|id| {
            let text = read.text("ley", id).unwrap().unwrap_or_default();
            (
                id,
                text.lines().next().unwrap_or_default().contains("Art. 7.-"),
            )
        })
        .collect();
    drop(read);
    db.write(|tx| {
        for (id, near) in &parts {
            tx.set_embedding("ley", *id, if *near { &[1.0, 0.0] } else { &[0.0, 1.0] })?;
        }
        Ok(())
    })
    .unwrap();
    let read = db.begin_read().unwrap();
    let first = |question: &str| {
        let found = recall(
            &read,
            "ley",
            &RecallQuery::new()
                .text(question)
                .embedding(vec![1.0, 0.0])
                .limit(3),
        )
        .unwrap();
        let text = read
            .text("ley", found[0].node.id)
            .unwrap()
            .unwrap_or_default();
        text.lines().next().unwrap_or_default().to_owned()
    };
    // The part the question names comes first, whatever the vector says.
    assert!(first("¿Qué dice el artículo 4?").ends_with("Art. 4.- Conformación"));
    // Without a named part, or one the words do not find, the vector
    // counts as before.
    assert!(first("xyzzy").ends_with("Art. 7.- Pleno"));
    assert!(first("artículo 99").ends_with("Art. 7.- Pleno"));
}

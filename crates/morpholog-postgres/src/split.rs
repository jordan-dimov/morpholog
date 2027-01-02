//! A predicate's claims split by one field, and the lists that say where.
//!
//! The claims go to [`PARTS`] parts by PostgreSQL's hash of the field's
//! key, so acts on different cases read and write different parts. A claim
//! sought by another field could be in any of them. A list answers that:
//! for each listed field, the parts' field of every claim by its key. The
//! database keeps it, by a trigger, so whatever writes a claim writes it.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::compiled::{seek_expression, short_digest};
use crate::sql_quote::quote_literal;

const PARTS: usize = 64;

/// How a predicate is split, by the positions of its fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Split {
    pub(crate) by: usize,
    /// The fields a claim is found by without the one it is split by.
    pub(crate) listed: BTreeSet<usize>,
}

fn list_of(predicate: &str) -> String {
    format!("ids_of_{}", short_digest(predicate))
}

fn keeper_of(predicate: &str) -> String {
    format!("keep_ids_of_{}", short_digest(predicate))
}

impl Split {
    /// The split of a part whose partition key PostgreSQL renders as `key`,
    /// with the fields its trigger or its lists name.
    pub(crate) fn read(key: &str, listed: &[i32]) -> Option<Self> {
        let by = key.split_once("arguments -> ")?.1;
        let end = by.find(|c: char| !c.is_ascii_digit())?;
        Some(Self {
            by: by[..end].parse().ok()?,
            listed: listed
                .iter()
                .map(|f| usize::try_from(*f).ok())
                .collect::<Option<_>>()?,
        })
    }

    /// What `CREATE TABLE` says of a table split this way.
    pub(crate) fn partition_by(&self) -> String {
        format!("PARTITION BY HASH (({}))", seek_expression("", self.by))
    }

    /// The parts of `table`, still without their keys.
    pub(crate) fn create_parts(table: &str) -> String {
        each_part(table, |part, at| {
            format!(
                "CREATE TABLE morpholog.{part} PARTITION OF morpholog.{table}
                     FOR VALUES WITH (MODULUS {PARTS}, REMAINDER {at});"
            )
        })
    }

    /// The key that one table has, on each part: PostgreSQL keeps none over
    /// parts chosen by an expression. Equal claims have one field's value
    /// and so one part, which makes the parts' keys the whole's.
    pub(crate) fn key_parts(table: &str) -> String {
        each_part(table, |part, _| {
            format!(
                "ALTER TABLE morpholog.{part} ADD PRIMARY KEY (predicate_name, arguments_hash);"
            )
        })
    }

    /// The lists of `fields`, filled from the claims in `table`, and the
    /// trigger that keeps every listed one. `new` where there was no list.
    pub(crate) fn create_lists(
        &self,
        predicate: &str,
        table: &str,
        fields: &BTreeSet<usize>,
        new: bool,
    ) -> String {
        if fields.is_empty() {
            return String::new();
        }
        let (list, keeper) = (list_of(predicate), keeper_of(predicate));
        let mut sql = String::new();
        if new {
            let about = quote_literal(&format!("Where each claim of {predicate} is, by field."));
            let _ = write!(
                sql,
                "CREATE TABLE morpholog.{list} (
                     field int NOT NULL, digest bytea NOT NULL, place bytea NOT NULL,
                     arguments_hash bytea NOT NULL,
                     PRIMARY KEY (field, digest, place, arguments_hash)
                 ) PARTITION BY LIST (field);
                 COMMENT ON TABLE morpholog.{list} IS {about};"
            );
        }
        for field in fields {
            let _ = write!(
                sql,
                "CREATE TABLE morpholog.{list}_{field} PARTITION OF morpholog.{list} FOR VALUES IN ({field});
                 INSERT INTO morpholog.{list} SELECT {} FROM morpholog.{table} c;",
                self.row("c.", *field)
            );
        }
        let _ = write!(
            sql,
            "CREATE OR REPLACE FUNCTION morpholog.{keeper}() RETURNS trigger
                 LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
             BEGIN
                 IF TG_OP <> 'INSERT' THEN
                     DELETE FROM morpholog.{list}
                      WHERE (field, digest, place, arguments_hash) IN ({});
                 END IF;
                 IF TG_OP <> 'DELETE' THEN
                     INSERT INTO morpholog.{list} VALUES {};
                 END IF;
                 RETURN NULL;
             END $$;
             REVOKE ALL ON FUNCTION morpholog.{keeper}() FROM PUBLIC;",
            self.rows("OLD."),
            self.rows("NEW."),
        );
        if !new {
            let _ = write!(sql, "DROP TRIGGER {keeper} ON morpholog.{table};");
        }
        // Its arguments record which fields are listed, so that a list
        // somebody drops is missed.
        let listed: Vec<String> = self.listed.iter().map(|f| format!("'{f}'")).collect();
        let _ = write!(
            sql,
            "CREATE TRIGGER {keeper} AFTER INSERT OR UPDATE OR DELETE ON morpholog.{table}
                 FOR EACH ROW EXECUTE FUNCTION morpholog.{keeper}({});",
            listed.join(", ")
        );
        sql
    }

    /// A claim's rows, one in each list.
    fn rows(&self, claim: &str) -> String {
        let rows = self.listed.iter();
        rows.map(|f| format!("({})", self.row(claim, *f)))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Counts the rows the lists of `predicate` hold, those the claims give
    /// and the lists lack, and those the lists hold beyond them. Whole rows
    /// are compared, each as often as it is there, so one that sends a claim
    /// to the wrong place is both missing and extra. With no `list`
    /// there, every row is missing.
    pub(crate) fn compare_lists(&self, predicate: &str, list: Option<&str>) -> String {
        let held = list.map_or(String::new(), |list| {
            format!(
                "UNION ALL
                             SELECT field, digest, place, arguments_hash, false FROM morpholog.{list}"
            )
        });
        format!(
            "SELECT coalesce(sum(held), 0)::bigint AS held,
                    coalesce(sum(greatest(due - held, 0)), 0)::bigint AS missing,
                    coalesce(sum(greatest(held - due, 0)), 0)::bigint AS extra
               FROM (SELECT count(*) FILTER (WHERE is_due) AS due,
                            count(*) FILTER (WHERE NOT is_due) AS held
                       FROM (SELECT r.*, true AS is_due FROM morpholog.claims c
                              CROSS JOIN LATERAL (VALUES {}) r (field, digest, place, arguments_hash)
                              WHERE c.predicate_name = {}
                             {held}) entry
                      GROUP BY field, digest, place, arguments_hash) each_row",
            self.rows("c."),
            quote_literal(predicate)
        )
    }

    /// A claim's row in the list of `field`.
    fn row(&self, claim: &str, field: usize) -> String {
        format!(
            "{field}, {}, {}, {claim}arguments_hash",
            seek_expression(claim, field),
            seek_expression(claim, self.by)
        )
    }

    /// Whoever may read the claims may read where they are. Nobody but the
    /// owner writes it, or calls what does.
    pub(crate) fn let_readers_read(predicate: &str) -> String {
        let (list, keeper) = (list_of(predicate), keeper_of(predicate));
        format!(
            "DO $$ DECLARE given record; BEGIN
                 FOR given IN
                     SELECT DISTINCT a.grantee::regrole AS grantee FROM pg_proc p, aclexplode(p.proacl) a
                      WHERE p.oid = 'morpholog.{keeper}()'::regprocedure
                        AND a.grantee NOT IN (0, p.proowner)
                 LOOP
                     EXECUTE format('REVOKE ALL ON FUNCTION morpholog.{keeper}() FROM %s CASCADE', given.grantee);
                 END LOOP;
                 FOR given IN
                     SELECT DISTINCT CASE a.grantee WHEN 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END AS grantee
                       FROM pg_class c, aclexplode(c.relacl) a
                      WHERE c.oid = 'morpholog.claims'::regclass AND a.grantee <> c.relowner
                        AND a.privilege_type = 'SELECT'
                 LOOP
                     EXECUTE format('GRANT SELECT ON morpholog.{list} TO %s', given.grantee);
                 END LOOP;
             END $$;"
        )
    }

    /// The table of the lists, where any field is listed.
    pub(crate) fn list(&self, predicate: &str) -> Option<String> {
        (!self.listed.is_empty()).then(|| list_of(predicate))
    }

    /// Once the split claims are gone, and the trigger with them. Whatever
    /// is left of the lists goes, so that they can be made anew.
    pub(crate) fn drop_lists(predicate: &str) -> String {
        format!(
            "DROP TABLE IF EXISTS morpholog.{}; DROP FUNCTION IF EXISTS morpholog.{}();",
            list_of(predicate),
            keeper_of(predicate)
        )
    }
}

fn each_part(table: &str, sql: impl Fn(String, usize) -> String) -> String {
    (0..PARTS)
        .map(|at| sql(format!("{table}_{at}"), at))
        .collect()
}

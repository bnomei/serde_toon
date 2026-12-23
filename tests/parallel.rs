#[cfg(feature = "parallel")]
mod parallel_tests {
    use std::fmt::Write;

    use serde::Deserialize;
    use serde_json::{json, Value};

    /// Enough rows for `from_str_parallel` to use several threads.
    const ROWS: usize = 20_000;

    #[derive(Deserialize)]
    struct Row<T> {
        id: T,
    }

    fn table(id: impl Fn(usize) -> String) -> String {
        let mut input = format!("[{ROWS}]{{id}}:");
        for row in 0..ROWS {
            write!(input, "\n  {}", id(row)).unwrap();
        }
        input
    }

    #[test]
    fn from_str_parallel_keeps_rows_in_order() {
        let input = table(|row| row.to_string());
        let expected: Vec<Value> = (0..ROWS).map(|id| json!({ "id": id })).collect();
        assert_eq!(
            serde_toon::from_str_parallel::<Value>(&input).unwrap(),
            expected
        );
        let rows = serde_toon::from_str_parallel::<Row<usize>>(&input).unwrap();
        assert!(rows.iter().map(|row| row.id).eq(0..ROWS));
    }

    #[test]
    fn from_str_parallel_reports_the_first_bad_row() {
        let input = table(|row| match row {
            9_000 => "first".to_string(),
            9_001 | 19_999 => "later".to_string(),
            _ => "x".to_string(),
        });
        let err = serde_toon::from_str_parallel::<Row<char>>(&input)
            .map(|rows| rows.into_iter().map(|row| row.id).collect::<Vec<_>>())
            .unwrap_err();
        assert!(err.to_string().contains("\"first\""), "{err}");
    }
}

// Shared by the exhaustive coverage check in due-session and the CLI rendering test.
macro_rules! follow_event_samples {
    ($check:ident) => {
        $check! {
            Prompt {
                at: Some(1_000),
                head: "Read the file.".into(),
                during: None,
                text: "Read the file.".into(),
                tag: None,
                entrypoint: None,
            },
            Started { n: 1, at: Some(1_000), trigger: None },
            Tool { name: "Read".into(), at: None, input: None, id: Some("call-1".into()) },
            ToolResult { id: "call-1".into(), output: Some("Read.".into()) },
            Note { at: Some(2_000), text: "Reading.".into() },
            Ended {
                n: 1,
                reason: "end_turn".into(),
                text: Some("Done.".into()),
                at: Some(3_000),
                took_s: Some(2.0),
                seen: None,
            },
            Interrupted {
                n: 1,
                reason: "interrupted".into(),
                at: Some(3_000),
                took_s: Some(2.0),
            },
        }
    };
}

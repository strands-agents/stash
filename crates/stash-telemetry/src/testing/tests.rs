use super::scratch;

#[test]
fn each_call_gets_a_folder_of_its_own() {
    let first = scratch("race");
    let file = first.join("mine");
    std::fs::write(&file, "kept").expect("a file in the first folder");

    let second = scratch("race");

    assert_ne!(first, second, "two calls with one label shared a folder");
    assert_eq!(
        std::fs::read_to_string(&file).ok().as_deref(),
        Some("kept"),
        "the second call took away the folder of the first",
    );
    assert!(
        std::fs::read_dir(&second)
            .expect("the second folder")
            .next()
            .is_none(),
        "a new folder is empty",
    );
}

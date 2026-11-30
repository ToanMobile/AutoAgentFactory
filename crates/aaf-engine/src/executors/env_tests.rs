use super::*;

fn base_env(home: &str) -> ExecEnv {
    ExecEnv {
        home: Some(home.to_string()),
        ..ExecEnv::default()
    }
}

#[test]
fn pins_gradle_and_stable_android_home_when_unset() {
    let env = base_env("/Users/tester");
    let mut spec_env = Vec::new();
    inject_toolchain_cache_env(&env, &mut spec_env);
    let out = agent_env(&env, &spec_env);
    assert!(out.contains(&(
        "GRADLE_USER_HOME".to_string(),
        "/Users/tester/.gradle".to_string()
    )));
    assert!(out.contains(&(
        "ANDROID_USER_HOME".to_string(),
        "/Users/tester/.cache/aaf-android-home".to_string()
    )));
    assert!(out.contains(&(
        "ANDROID_PREFS_ROOT".to_string(),
        "/Users/tester/.cache/aaf-android-home".to_string()
    )));
}

#[test]
fn respects_explicit_parent_gradle_and_android_homes() {
    let mut env = base_env("/Users/tester");
    env.parent_env.push((
        "GRADLE_USER_HOME".to_string(),
        "/opt/custom-gradle".to_string(),
    ));
    env.parent_env.push((
        "ANDROID_USER_HOME".to_string(),
        "/opt/custom-android".to_string(),
    ));
    let mut spec_env = Vec::new();
    inject_toolchain_cache_env(&env, &mut spec_env);
    let out = agent_env(&env, &spec_env);
    assert!(out.contains(&(
        "GRADLE_USER_HOME".to_string(),
        "/opt/custom-gradle".to_string()
    )));
    assert!(out.contains(&(
        "ANDROID_USER_HOME".to_string(),
        "/opt/custom-android".to_string()
    )));
    assert!(!out.iter().any(|(k, _)| k == "ANDROID_PREFS_ROOT"));
}

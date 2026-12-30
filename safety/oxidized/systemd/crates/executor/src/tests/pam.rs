use super::*;
use std::ptr;

use sd_basic::unit_def::ExecDirectoryType;
use systemd_core::exec_credential::ExecLoadCredential;
use systemd_core::execute::ExecFlags;

/// Calls the function like libpam, and returns the code and the answers.
fn call(data: &ConvData, messages: &[(i32, &CStr)]) -> (i32, Vec<Option<String>>) {
    let messages: Vec<PamMessage> = messages
        .iter()
        .map(|(msg_style, m)| PamMessage {
            msg_style: *msg_style,
            msg: m.as_ptr(),
        })
        .collect();
    let first = messages.as_ptr();
    let mut responses = ptr::null_mut();
    let n = i32::try_from(messages.len()).unwrap();
    let userdata = (&raw const *data).cast_mut().cast();
    // SAFETY: the arguments are what libpam passes, and outlive the call.
    let code = unsafe { ask_password_conv(n, &raw const first, &raw mut responses, userdata) };
    if responses.is_null() {
        return (code, Vec::new());
    }
    // SAFETY: there is one response per message.
    let list = unsafe { std::slice::from_raw_parts(responses, messages.len()) };
    let answers = list
        .iter()
        .map(|r| {
            if r.resp.is_null() {
                return None;
            }
            // SAFETY: a string from strdup().
            let answer = unsafe { CStr::from_ptr(r.resp) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: as above, and nobody else frees it.
            unsafe { libc::free(r.resp.cast()) };
            Some(answer)
        })
        .collect();
    // SAFETY: from calloc().
    unsafe { libc::free(responses.cast()) };
    (code, answers)
}

#[test]
fn answers_come_from_the_credentials_of_the_service() {
    let runtime = std::env::temp_dir().join(format!("test-executor-pam-{}", std::process::id()));
    let dir = runtime.join("credentials/foo.service");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("pam.authtok.login"), "secret").unwrap();

    let mut context = ExecContext {
        pam_name: Some("login".into()),
        ..Default::default()
    };
    let id = String::from("pam.authtok.login");
    let credential = ExecLoadCredential {
        id: id.clone(),
        path: "/dev/null".into(),
        encrypted: false,
    };
    context.load_credentials.insert(id, credential);
    let mut params = ExecParameters {
        flags: ExecFlags::SETUP_CREDENTIALS,
        unit_id: Some("foo.service".into()),
        ..Default::default()
    };
    params.prefix[ExecDirectoryType::Runtime as usize] = Some(runtime.to_str().unwrap().into());
    let data = ConvData {
        context: &context,
        params: &params,
    };

    assert_eq!(call(&data, &[]), (PAM_SUCCESS, vec![]));
    let messages = [
        (PAM_TEXT_INFO, c"Welcome"),
        (PAM_PROMPT_ECHO_OFF, c"Password:"),
        (PAM_ERROR_MSG, c"Caps lock?"),
        (PAM_PROMPT_ECHO_ON, c"Again:"),
    ];
    let secret = || Some("secret".to_owned());
    assert_eq!(
        call(&data, &messages),
        (PAM_SUCCESS, vec![None, secret(), None, secret()])
    );
    assert_eq!(call(&data, &[(42, c"?")]), (PAM_CONV_ERR, vec![]));

    std::fs::remove_dir_all(&runtime).unwrap();
}

use super::*;
use std::sync::Mutex;

/// A phone that answers from a script and remembers what it was asked.
#[derive(Default)]
struct Fake {
    devices: String,
    /// (command prefix, answer), first match wins.
    answers: Vec<(&'static str, Vec<u8>)>,
    calls: Mutex<Vec<(String, Option<String>)>>,
}

impl Fake {
    fn one() -> Fake {
        Fake {
            devices: "List of devices attached\n0A1B2C3D4E5F6789         device usb:3-3 product:taimen model:Pixel_2_XL device:taimen transport_id:1\n\n".into(),
            ..Fake::default()
        }
    }

    fn answer(mut self, prefix: &'static str, out: impl Into<Vec<u8>>) -> Fake {
        self.answers.push((prefix, out.into()));
        self
    }

    fn calls(&self) -> Vec<(String, Option<String>)> {
        self.calls.lock().unwrap().clone()
    }

    fn reply(&self, command: &str, stdin: Option<&[u8]>) -> Vec<u8> {
        self.calls.lock().unwrap().push((
            command.to_string(),
            stdin.map(|s| String::from_utf8_lossy(s).into_owned()),
        ));
        self.answers
            .iter()
            .find(|(p, _)| command.starts_with(p))
            .map(|(_, a)| a.clone())
            .unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl Bridge for Fake {
    async fn devices(&self) -> Result<String> {
        Ok(self.devices.clone())
    }
    async fn shell(&self, _: &str, command: &str, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
        Ok(self.reply(command, stdin))
    }
    async fn exec_out(&self, _: &str, command: &str) -> Result<Vec<u8>> {
        Ok(self.reply(command, None))
    }
    async fn install(&self, _: &str, apk: &std::path::Path) -> Result<String> {
        Ok(self
            .reply(&format!("install {}", apk.display()), None)
            .len()
            .to_string())
    }
}

/// The Google sign-in screen, trimmed from a real dump to its shape: a system
/// bar window, a page with a heading, a field, two links and a button.
const SIGN_IN: &str = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation="0"><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.google.android.gms" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,0][1440,2880]"><node index="0" text="" resource-id="" class="android.widget.ScrollView" package="com.google.android.gms" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="true" focused="false" scrollable="true" long-clickable="false" password="false" selected="false" bounds="[0,98][1440,2400]"><node index="0" text="Sign in" resource-id="headingText" class="android.widget.TextView" package="com.google.android.gms" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[100,440][1340,540]" /><node index="1" text="" resource-id="identifierId" class="android.widget.EditText" package="com.google.android.gms" content-desc="" hint="Email or phone" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="true" scrollable="false" long-clickable="true" password="false" selected="false" bounds="[85,1022][1355,1216]" /><node index="2" text="Forgot email?" resource-id="" class="android.widget.Button" package="com.google.android.gms" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[85,1240][400,1320]" /><node index="3" text="" resource-id="" class="android.view.View" package="com.google.android.gms" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,1400][1440,1500]" /></node><node index="1" text="Create account" resource-id="" class="android.widget.Button" package="com.google.android.gms" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[85,2500][500,2620]" /><node index="2" text="Next" resource-id="" class="android.widget.Button" package="com.google.android.gms" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[1080,2497][1356,2620]" /><node index="3" text="Tom &amp; Jerry&#39;s &#x1F600;" resource-id="" class="android.widget.TextView" package="com.google.android.gms" content-desc="" checkable="false" checked="false" clickable="false" enabled="false" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,2650][1440,2700]" /></node><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.android.systemui" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,0][1440,98]"><node index="0" text="2:40" resource-id="com.android.systemui:id/clock" class="android.widget.TextView" package="com.android.systemui" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[40,10][160,90]" /></node></hierarchy>"#;

fn dump_reply() -> Vec<u8> {
    format!("{SIGN_IN}UI hierchary dumped to: /dev/tty\n").into_bytes()
}

async fn run(phone: &Phone, args: Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::env::temp_dir(),
    };
    match phone.run(args, &ctx).await {
        ToolOut::Done(d) => d,
        ToolOut::Deferred(_) => panic!("unexpected deferred tool output"),
    }
}

#[test]
fn parses_the_dump_into_elements_worth_naming() {
    let nodes = ui::parse(SIGN_IN);
    assert_eq!(nodes.len(), 11, "every node, layout included");
    let els = ui::elements(&nodes, 7);
    let labels: Vec<String> = els.iter().map(|e| e.node.label()).collect();
    assert_eq!(
        labels,
        [
            "", // the scrollable container, named by nothing but kept: it can be scrolled
            "Sign in",
            "Email or phone",
            "Forgot email?",
            "Create account",
            "Next",
            "Tom & Jerry's 😀",
            "2:40"
        ]
    );
    assert_eq!(els[0].r#ref, "p7_1");
    assert_eq!(els[5].node.bounds.unwrap().center(), (1218, 2558));
    let text = ui::describe(&els);
    assert!(
        text.contains(r#"p7_3 EditText "Email or phone" [editable, long-pressable, focused]"#),
        "{text}"
    );
    assert!(
        text.contains(r#"p7_7 TextView "Tom & Jerry's 😀" [disabled]"#),
        "{text}"
    );
    assert_eq!(ui::foreground(&nodes), Some("com.google.android.gms"));
}

#[test]
fn junk_is_not_a_panic() {
    assert!(ui::parse("").is_empty());
    assert!(ui::parse("ERROR: could not get idle state.").is_empty());
    assert!(ui::parse("<node bounds=\"[1,2][3\" text=\"a>b\"").is_empty());
    let n = ui::parse("<node text=\"a > b\" bounds=\"[0,0][10,10]\"/>");
    assert_eq!(n[0].text, "a > b");
    assert_eq!(ui::unescape("&bogus; &amp &#xZZ;"), "&bogus; &amp &#xZZ;");
}

#[test]
fn devices_and_their_states() {
    let all = parse_devices(
        "List of devices attached\n* daemon started successfully\nABC unauthorized usb:1-1 transport_id:2\n192.168.1.5:5555 device product:x model:Pixel_7 device:y transport_id:3\n",
    );
    assert_eq!(all.len(), 2);
    assert!(!all[0].ready());
    assert_eq!(all[0].usb.as_deref(), Some("1-1"));
    assert_eq!(all[1].name(), "Pixel 7 (192.168.1.5:5555)");
}

#[test]
fn text_becomes_input_text_arguments() {
    use keys::Chunk::{Enter, Text};
    assert_eq!(keys::chunks("a b").unwrap(), [Text("a%sb".into())]);
    // `%s` would be read as a space, so the pair is split across two calls.
    assert_eq!(
        keys::chunks("100%sure").unwrap(),
        [Text("100%".into()), Text("sure".into())]
    );
    assert_eq!(
        keys::chunks("one\ntwo").unwrap(),
        [Text("one".into()), Enter, Text("two".into())]
    );
    assert_eq!(
        keys::chunks("'$(rm -rf /)\"").unwrap(),
        [Text("'$(rm%s-rf%s/)\"".into())]
    );
    let err = keys::chunks("Grüße").unwrap_err().to_string();
    assert!(err.contains("ASCII") && err.contains("'ü'"), "{err}");
}

#[test]
fn key_names_are_the_ones_a_model_knows() {
    assert_eq!(keys::keycode("Enter").unwrap(), "KEYCODE_ENTER");
    assert_eq!(keys::keycode("back").unwrap(), "KEYCODE_BACK");
    assert_eq!(keys::keycode("ArrowUp").unwrap(), "KEYCODE_DPAD_UP");
    assert_eq!(keys::keycode("recents").unwrap(), "KEYCODE_APP_SWITCH");
    assert_eq!(keys::keycode("a").unwrap(), "KEYCODE_A");
    assert_eq!(keys::keycode("KEYCODE_CAMERA").unwrap(), "KEYCODE_CAMERA");
    assert!(keys::keycode("KEYCODE_X; reboot").is_err());
    assert!(keys::keycode("ctrl+c").is_err());
}

#[test]
fn a_screenshot_is_scaled_and_its_mapping_measured() {
    let img = image::RgbImage::from_pixel(1440, 2880, image::Rgb([10, 20, 30]));
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let (small, look) = fit(png.get_ref()).unwrap();
    assert_eq!(look.screen, (1440, 2880));
    assert_eq!(look.image, (640, 1280));
    let decoded = image::load_from_memory(&small).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (640, 1280));
    // The centre of image pixel (320, 640) is device (721, 1441): the middle of
    // the 2.25-pixel square it stands for.
    assert_eq!(look.screen_point(320, 640).unwrap(), (721, 1441));
    assert_eq!(look.screen_point(0, 0).unwrap(), (1, 1));
    assert_eq!(look.screen_point(639, 1279).unwrap(), (1438, 2878));
    assert!(look.screen_point(640, 0).is_err());
    assert!(look.explain().contains("640x1280 of the 1440x2880 screen"));
}

#[test]
fn scrolling_down_drags_the_finger_up() {
    let area = Bounds {
        x0: 0,
        y0: 100,
        x1: 1000,
        y1: 1100,
    };
    let (_, y0, _, y1) = scroll_path(area, "down").unwrap();
    assert!(y0 > y1);
    let (x0, _, x1, _) = scroll_path(area, "right").unwrap();
    assert!(x0 > x1);
    assert!(scroll_path(area, "sideways").is_err());
}

#[test]
fn package_names_resolve_or_refuse_with_candidates() {
    let pkgs = ["com.whatsapp", "com.whatsapp.w4b", "com.android.vending"];
    assert_eq!(
        resolve_package(&pkgs, "com.whatsapp").unwrap(),
        "com.whatsapp"
    );
    assert_eq!(
        resolve_package(&pkgs, "vending").unwrap(),
        "com.android.vending"
    );
    let err = resolve_package(&pkgs, "whats").unwrap_err().to_string();
    assert!(err.contains("com.whatsapp.w4b"), "{err}");
    assert!(resolve_package(&pkgs, "signal").is_err());
}

#[test]
fn status_reads_focus_and_wakefulness() {
    let (focus, awake) = parse_status(
        "  mCurrentFocus=Window{c758ae7 u0 com.android.vending/com.google.android.finsky.Main}\n  mWakefulness=Asleep\n",
    );
    assert_eq!(
        focus.as_deref(),
        Some("com.android.vending/com.google.android.finsky.Main")
    );
    assert_eq!(awake, Some(false));
    assert_eq!(parse_status("mCurrentFocus=null\n").0, None);
}

#[tokio::test]
async fn a_ref_taps_the_centre_of_its_element() {
    let fake = Arc::new(Fake::one().answer("uiautomator dump", dump_reply()));
    let phone = Phone::with(fake.clone());
    let read = run(&phone, json!({"action": "read"})).await;
    assert!(!read.is_error, "{}", read.text);
    assert!(
        read.text.contains("com.google.android.gms, 8 elements"),
        "{}",
        read.text
    );
    let next = read
        .text
        .lines()
        .find(|l| l.contains("\"Next\""))
        .and_then(|l| l.split_whitespace().next())
        .unwrap()
        .to_string();
    let tap = run(&phone, json!({"action": "tap", "ref": next})).await;
    assert!(!tap.is_error, "{}", tap.text);
    assert!(tap.text.contains("Button \"Next\""), "{}", tap.text);
    assert_eq!(fake.calls().last().unwrap().0, "input tap 1218 2558");
}

#[tokio::test]
async fn refs_from_an_older_read_are_refused() {
    let fake = Arc::new(Fake::one().answer("uiautomator dump", dump_reply()));
    let phone = Phone::with(fake.clone());
    run(&phone, json!({"action": "read"})).await;
    run(&phone, json!({"action": "read"})).await;
    let tap = run(&phone, json!({"action": "tap", "ref": "p1_2"})).await;
    assert!(tap.is_error);
    assert!(tap.text.contains("older read"), "{}", tap.text);
    let disabled = run(&phone, json!({"action": "tap", "ref": "p2_7"})).await;
    assert!(disabled.text.contains("disabled"), "{}", disabled.text);
}

#[tokio::test]
async fn coordinates_need_a_screenshot_first() {
    let phone = Phone::with(Arc::new(Fake::one()));
    let tap = run(&phone, json!({"action": "tap", "x": 10, "y": 10})).await;
    assert!(tap.is_error);
    assert!(tap.text.contains("no screenshot"), "{}", tap.text);
}

#[tokio::test]
async fn typed_text_goes_through_stdin_and_is_not_echoed() {
    let fake = Arc::new(Fake::one().answer("uiautomator dump", dump_reply()));
    let phone = Phone::with(fake.clone());
    run(&phone, json!({"action": "read"})).await;
    let done = run(
        &phone,
        json!({"action": "type", "ref": "p1_3", "text": "hunter2 x", "submit": true}),
    )
    .await;
    assert!(!done.is_error, "{}", done.text);
    assert!(!done.text.contains("hunter2"), "{}", done.text);
    assert!(
        done.text.contains("typed 9 characters into p1_3"),
        "{}",
        done.text
    );
    let calls = fake.calls();
    assert_eq!(calls[calls.len() - 2].0, "input tap 720 1119");
    let (cmd, stdin) = calls.last().unwrap();
    assert_eq!(cmd, TYPE_LOOP);
    assert!(!cmd.contains("hunter2"));
    assert_eq!(stdin.as_deref(), Some("Thunter2%sx\nE\n"));
}

#[tokio::test]
async fn no_phone_and_several_phones_say_what_to_do() {
    let none = Phone::with(Arc::new(Fake {
        devices: "List of devices attached\n\n".into(),
        ..Fake::default()
    }));
    let r = run(&none, json!({"action": "read"})).await;
    assert!(r.text.contains("no phone is connected"), "{}", r.text);

    let two = Phone::with(Arc::new(Fake {
        devices: "List of devices attached\nA device model:One\nB device model:Two\n".into(),
        ..Fake::default()
    }));
    let r = run(&two, json!({"action": "read"})).await;
    assert!(r.text.contains("pass device"), "{}", r.text);

    let unauth = Phone::with(Arc::new(Fake {
        devices: "List of devices attached\nA unauthorized\n".into(),
        ..Fake::default()
    }));
    let r = run(&unauth, json!({"action": "screenshot"})).await;
    assert!(r.text.contains("Allow USB debugging"), "{}", r.text);
}

#[tokio::test]
async fn forks_keep_their_own_refs() {
    let fake = Arc::new(Fake::one().answer("uiautomator dump", dump_reply()));
    let phone = Phone::with(fake.clone());
    run(&phone, json!({"action": "read"})).await;
    let other = phone.fork();
    let r = run(&other, json!({"action": "tap", "ref": "p1_6"})).await;
    assert!(r.text.contains("no read of this phone yet"), "{}", r.text);
}

#[tokio::test]
async fn a_person_holding_the_phone_stops_input_and_staleness_is_said() {
    let fake = Arc::new(Fake::one().answer("uiautomator dump", dump_reply()));
    let hub = Arc::new(live::Hub::new("adb".into()));
    let phone = Phone::with(fake.clone()).with_hub(hub.clone());
    run(&phone, json!({"action": "read"})).await;
    hub.take("0A1B2C3D4E5F6789", 9);
    let tap = run(&phone, json!({"action": "tap", "ref": "p1_6"})).await;
    assert!(tap.is_error);
    assert!(tap.text.contains("taken over"), "{}", tap.text);
    assert!(!fake.calls().iter().any(|(c, _)| c.starts_with("input")));
    let look = run(&phone, json!({"action": "read"})).await;
    assert!(!look.is_error, "looking is still allowed: {}", look.text);
    assert!(
        look.text.contains("A person used this phone"),
        "{}",
        look.text
    );
    hub.release("0A1B2C3D4E5F6789");
    let tap = run(&phone, json!({"action": "tap", "ref": "p2_6"})).await;
    assert!(
        tap.text.contains("A person used this phone"),
        "{}",
        tap.text
    );
    assert!(
        tap.text.contains("no read of this phone yet"),
        "refs went stale: {}",
        tap.text
    );
}

#[test]
fn the_definition_lists_every_action_it_accepts() {
    let phone = Phone::with(Arc::new(Fake::one()));
    let def = phone.definition();
    let actions = def.parameters["properties"]["action"]["enum"]
        .as_array()
        .unwrap();
    for a in actions {
        let parsed: Result<Action, _> = serde_json::from_value(a.clone());
        assert!(parsed.is_ok(), "{a} does not parse");
        assert!(
            def.description.contains(a.as_str().unwrap()),
            "{a} undocumented"
        );
    }
}

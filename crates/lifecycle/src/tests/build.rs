use super::*;

#[derive(Default)]
struct RecordingRunner {
    calls: Mutex<Vec<Vec<String>>>,
    fail: Mutex<bool>,
}

#[async_trait]
impl CommandRunner for RecordingRunner {
    async fn run(&self, name: &OsStr, args: &[OsString]) -> std::result::Result<Vec<u8>, RunError> {
        let mut call = vec![name.to_string_lossy().into_owned()];
        call.extend(args.iter().map(|arg| arg.to_string_lossy().into_owned()));
        self.calls.lock().unwrap().push(call);
        if *self.fail.lock().unwrap() {
            Err(RunError::new(
                io::Error::other("exit 1"),
                b"image is locked".to_vec(),
            ))
        } else {
            Ok(Vec::new())
        }
    }
}

#[tokio::test]
async fn qemu_img_resizer() {
    let runner = Arc::new(RecordingRunner::default());
    let resizer = QemuImgResizer {
        runner: runner.clone(),
        ..QemuImgResizer::default()
    };
    resizer
        .resize_overlay(Path::new("/tmp/test.qcow2"), 30)
        .await
        .unwrap();
    assert_eq!(
        runner.calls.lock().unwrap()[0],
        ["qemu-img", "resize", "/tmp/test.qcow2", "30G"]
    );
}

#[tokio::test]
async fn qemu_img_resizer_custom_binary() {
    let runner = Arc::new(RecordingRunner::default());
    let resizer = QemuImgResizer {
        runner: runner.clone(),
        qemu_img: "/opt/qemu-img".into(),
    };
    resizer.resize_overlay(Path::new("disk"), 5).await.unwrap();
    assert_eq!(runner.calls.lock().unwrap()[0][0], "/opt/qemu-img");
}

#[tokio::test]
async fn qemu_img_resizer_failure() {
    let runner = Arc::new(RecordingRunner::default());
    *runner.fail.lock().unwrap() = true;
    let error = QemuImgResizer {
        runner,
        ..QemuImgResizer::default()
    }
    .resize_overlay(Path::new("disk"), 5)
    .await
    .unwrap_err();
    assert!(error.to_string().contains("qemu-img resize"));
    assert!(error.to_string().contains("image is locked"));
}

#[tokio::test]
async fn qemu_img_resizer_rejects_non_positive() {
    let runner = Arc::new(RecordingRunner::default());
    let resizer = QemuImgResizer {
        runner: runner.clone(),
        ..QemuImgResizer::default()
    };
    assert!(resizer.resize_overlay(Path::new("disk"), 0).await.is_err());
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[test]
fn new_manager_requires_a_storage_dir() {
    // Every dependency is a `Config::new` argument, so the type system
    // enforces it. A path is a value, and an empty one is refused.
    let config = |storage_dir: PathBuf| {
        Config::new(
            Arc::new(Fake::default()),
            Arc::new(TestStore::default()),
            Arc::new(TestImages::new(
                Arc::new(Fake::default()),
                Arc::new(TestIso::default()),
                PathBuf::new(),
            )),
            Arc::new(TestIso::default()),
            Plan::new("10.77.0.0/16").unwrap(),
            storage_dir,
        )
    };
    let temp = tempfile::tempdir().unwrap();
    assert!(Manager::new(config(temp.path().into())).is_ok());
    assert!(matches!(
        Manager::new(config(PathBuf::new())),
        Err(Error::Config(_))
    ));
}

/// Zero keeps its meaning (SPEC 10.2): a zero cooldown is no cooldown, not
/// a request for the default. A zero that has no meaning is refused.
#[test]
fn manager_takes_values_as_given() {
    let build = |edit: fn(&mut Config)| {
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::new(
            Arc::new(Fake::default()),
            Arc::new(TestStore::default()),
            Arc::new(TestImages::new(
                Arc::new(Fake::default()),
                Arc::new(TestIso::default()),
                PathBuf::new(),
            )),
            Arc::new(TestIso::default()),
            Plan::new("10.77.0.0/16").unwrap(),
            temp.path().into(),
        );
        edit(&mut config);
        Manager::new(config)
    };
    let manager = build(|config| config.name_cooldown = Duration::ZERO).unwrap();
    assert_eq!(manager.cooldown, Duration::ZERO);
    assert!(build(|config| config.batch_size = 0).is_err());
    assert!(build(|config| config.dns.clear()).is_err());
    assert!(build(|config| config.poll_interval = Duration::ZERO).is_err());
    assert!(build(|config| config.start_poll_interval = Duration::ZERO).is_err());
    assert!(build(|config| config.start_timeout = Duration::ZERO).is_err());
}

#[test]
fn manager_defaults() {
    let f = fixture(false, false);
    assert_eq!(f.manager.batch_size, 4);
    assert_eq!(f.manager.cooldown, Duration::from_secs(86400));
    assert_eq!(f.manager.poll_every, Duration::from_secs(30));
    assert!(
        f.manager
            .overlay_path(InstanceId::from_u128(0xabc))
            .ends_with("00000000-0000-0000-0000-000000000abc.qcow2")
    );
}

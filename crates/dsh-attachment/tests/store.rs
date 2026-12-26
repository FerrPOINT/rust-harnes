use base64::{Engine as _, engine::general_purpose::STANDARD};
use dsh_attachment::{AttachmentError, AttachmentStore};
use dsh_protocol::ids::AttachmentId;
use dsh_protocol::jsonrpc::{InlineImageBlock, InlineImageType};
use dsh_protocol::message::ImageMediaType;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGMQVDL+DwACFAFmBODefwAAAABJRU5ErkJggg==";

fn input(name: &str, data: &str, mime_type: ImageMediaType) -> InlineImageBlock {
    InlineImageBlock {
        content_type: InlineImageType::Expected,
        data: data.to_owned(),
        mime_type,
        name: Some(name.to_owned()),
    }
}

#[tokio::test]
async fn identical_images_share_an_immutable_object_and_keep_their_own_names() {
    let tmp = tempfile::tempdir().expect("scratch");
    let root = tmp.path().join("v1");
    let store = AttachmentStore::new(root.clone());
    let (a, b) = tokio::join!(
        store.admit(vec![input("C:\\work\\first.png", PNG, ImageMediaType::Png)]),
        store.admit(vec![input("/work/second.png", PNG, ImageMediaType::Png)]),
    );
    let a = a.expect("first writer").pop().expect("first reference");
    let b = b.expect("second writer").pop().expect("second reference");
    assert_eq!(a.attachment_id, b.attachment_id);
    assert_eq!(a.name.as_deref(), Some("first.png"));
    assert_eq!(b.name.as_deref(), Some("second.png"));
    assert_eq!((a.width, a.height), (1, 1));
    let restored = AttachmentStore::new(root.clone());
    assert_eq!(
        restored.load(&a).await.expect("restored bytes"),
        STANDARD.decode(PNG).unwrap()
    );
    let digest = a.attachment_id.as_str().strip_prefix("sha256:").unwrap();
    let shard = root.join("objects").join(&digest[..2]);
    assert_eq!(std::fs::read_dir(&shard).unwrap().count(), 1);
    let path = shard.join(digest);
    let mut corrupted = std::fs::read(&path).unwrap();
    corrupted[0] ^= 1;
    std::fs::write(&path, corrupted).expect("corrupt only the fixture object");
    assert!(matches!(
        restored.load(&a).await,
        Err(AttachmentError::InvalidReference)
    ));
    let mut forged = a;
    forged.attachment_id = AttachmentId::new("sha256:../../private");
    assert!(matches!(
        restored.load(&forged).await,
        Err(AttachmentError::InvalidReference)
    ));
}

#[tokio::test]
async fn invalid_batch_leaves_no_objects_and_dimension_metadata_is_checked() {
    let tmp = tempfile::tempdir().expect("scratch");
    let root = tmp.path().join("v1");
    let store = AttachmentStore::new(root.clone());
    let error = store
        .admit(vec![
            input("valid.png", PNG, ImageMediaType::Png),
            input("wrong.jpg", PNG, ImageMediaType::Jpeg),
        ])
        .await
        .expect_err("declared mime mismatch");
    assert!(matches!(error, AttachmentError::Format));
    assert!(!root.exists());
    let error = store
        .admit(vec![input("invalid.png", "aGlo!?", ImageMediaType::Png)])
        .await
        .expect_err("bad encoding");
    assert!(matches!(error, AttachmentError::Base64));
    let mut image = store
        .admit(vec![input("valid.png", PNG, ImageMediaType::Png)])
        .await
        .expect("store")
        .pop()
        .unwrap();
    image.width = 2;
    assert!(matches!(
        store.load(&image).await,
        Err(AttachmentError::InvalidReference)
    ));
}

#[tokio::test]
async fn normalizes_the_long_edge_and_projects_a_smaller_image_without_mutating_the_object() {
    let tmp = tempfile::tempdir().expect("scratch");
    let store = AttachmentStore::new(tmp.path().join("v1"));
    let raster = image::RgbaImage::from_pixel(9000, 1, image::Rgba([32, 64, 128, 128]));
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(raster)
        .write_to(&mut png, image::ImageFormat::Png)
        .expect("fixture PNG");
    let attachment = store
        .admit(vec![input(
            "wide.png",
            &STANDARD.encode(png.into_inner()),
            ImageMediaType::Png,
        )])
        .await
        .expect("admit")
        .pop()
        .unwrap();
    assert_eq!((attachment.width, attachment.height), (8192, 1));
    assert_eq!(attachment.original_dimensions.as_ref().unwrap().width, 9000);
    let initial_object = store.load(&attachment).await.expect("stored object");
    let (version, format) = store
        .for_request(&attachment, 4096, 1, 2 * 1024 * 1024)
        .await
        .expect("request image");
    assert_eq!(format, ImageMediaType::WebP);
    let decoded = image::load_from_memory(&version).expect("decoded request version");
    assert_eq!((decoded.width(), decoded.height()), (4096, 1));
    assert_eq!(decoded.to_rgba8().get_pixel(0, 0).0[3], 128);
    assert_eq!(
        store.load(&attachment).await.expect("unaltered object"),
        initial_object
    );
}

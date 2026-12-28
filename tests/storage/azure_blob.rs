//! Azure Blob 存储驱动集成测试（使用 testcontainers + Azurite）

#![expect(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aster_drive::storage::drivers::azure_blob::{
    AzureBlobDriver, AzureBlobDriverConfig, AzureBlobStaticCredentials,
};
use aster_drive_storage::{
    DirectDownloadOptions, DirectDownloadStorageDriver, ListStorageDriver, MultipartStorageDriver,
    PresignedUploadStorageDriver, StorageDriver, StorageErrorKind, StreamUploadDriver,
};
use base64::Engine as _;
use chrono::Utc;
use reqwest::StatusCode;
use testcontainers::{GenericImage, ImageExt, core::IntoContainerPort, runners::AsyncRunner};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

const AZURITE_IMAGE: &str = "mcr.microsoft.com/azure-storage/azurite";
const AZURITE_TAG: &str = "3.35.0";
const AZURITE_BLOB_PORT: u16 = 10000;
const AZURITE_ACCOUNT: &str = "devstoreaccount1";
const AZURITE_ACCOUNT_KEY: &str =
    "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
const AZURE_STORAGE_VERSION: &str = "2023-11-03";

fn presigned_put_request(
    client: &aster_forge_http::HttpClient,
    request: &aster_drive_storage::PresignedUploadRequest,
) -> aster_forge_http::HttpRequestBuilder {
    request
        .headers
        .iter()
        .fold(client.put(&request.url), |builder, (name, value)| {
            builder.header(name.as_str(), value.as_str())
        })
}

fn azure_driver(endpoint: &str, container: &str, base_path: &str) -> AzureBlobDriver {
    AzureBlobDriver::new(
        AzureBlobDriverConfig {
            endpoint: endpoint.to_string(),
            container: container.to_string(),
            base_path: base_path.to_string(),
            chunk_size: 5_242_880,
            ..Default::default()
        },
        AzureBlobStaticCredentials {
            account_name: AZURITE_ACCOUNT.to_string(),
            account_key: AZURITE_ACCOUNT_KEY.to_string(),
        },
    )
    .expect("create AzureBlobDriver")
}

fn shared_key_signature(string_to_sign: &str) -> String {
    use azure_core::credentials::Secret;
    use azure_core::hmac::hmac_sha256;

    hmac_sha256(
        string_to_sign,
        &Secret::new(AZURITE_ACCOUNT_KEY.to_string()),
    )
    .expect("sign Azurite shared key request")
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn create_container_if_needed(endpoint: &str, container: &str) -> Result<(), String> {
    let date = Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    let canonicalized_headers = format!("x-ms-date:{date}\nx-ms-version:{AZURE_STORAGE_VERSION}\n");
    let canonicalized_resource =
        format!("/{AZURITE_ACCOUNT}/{AZURITE_ACCOUNT}/{container}\nrestype:container");
    let string_to_sign =
        format!("PUT\n\n\n\n\n\n\n\n\n\n\n\n{canonicalized_headers}{canonicalized_resource}");
    let signature = shared_key_signature(&string_to_sign);
    let url = format!(
        "{}/{container}?restype=container",
        endpoint.trim_end_matches('/')
    );

    let response = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client")
        .put(url)
        .header(
            "Authorization",
            format!("SharedKey {AZURITE_ACCOUNT}:{signature}"),
        )
        .header("x-ms-date", date)
        .header("x-ms-version", AZURE_STORAGE_VERSION)
        .send()
        .await
        .map_err(|error| error.to_string())?;

    match response.status() {
        StatusCode::CREATED | StatusCode::CONFLICT => Ok(()),
        status => Err(format!(
            "create Azurite container failed with {status}: {}",
            response.text().await.unwrap_or_default()
        )),
    }
}

async fn wait_for_azurite_container(endpoint: &str, container: &str) {
    let mut last_err: Option<String> = None;
    let ready = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            match tokio::time::timeout(
                Duration::from_secs(3),
                create_container_if_needed(endpoint, container),
            )
            .await
            {
                Ok(Ok(())) => break,
                Ok(Err(error)) => last_err = Some(error),
                Err(_) => last_err = Some("create container attempt timed out".to_string()),
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await;

    if ready.is_err() {
        panic!(
            "timed out waiting for Azurite container {container} at {endpoint}: {}",
            last_err.unwrap_or_else(|| "unknown error".to_string())
        );
    }
}

fn unique_container_name() -> String {
    format!("az{:024}", &uuid::Uuid::new_v4().simple().to_string()[..24])
}

#[tokio::test]
async fn test_azure_blob_driver_e2e_with_azurite() {
    let container = GenericImage::new(AZURITE_IMAGE, AZURITE_TAG)
        .with_exposed_port(IntoContainerPort::tcp(AZURITE_BLOB_PORT))
        .with_cmd(vec![
            "azurite-blob",
            "--blobHost",
            "0.0.0.0",
            "--blobPort",
            "10000",
        ])
        .start()
        .await
        .expect("failed to start azurite container");

    let port = container
        .get_host_port_ipv4(IntoContainerPort::tcp(AZURITE_BLOB_PORT))
        .await
        .expect("resolve mapped azurite port");
    let endpoint = format!("http://127.0.0.1:{port}/{AZURITE_ACCOUNT}");
    let container_name = unique_container_name();
    wait_for_azurite_container(&endpoint, &container_name).await;

    let driver = azure_driver(&endpoint, &container_name, "itest/prefix");
    assert!(!driver.presigned_single_put_requires_etag());

    let data = b"hello azure blob";
    driver.put("docs/hello.txt", data).await.unwrap();
    assert!(driver.exists("docs/hello.txt").await.unwrap());
    assert!(!driver.exists("docs/missing.txt").await.unwrap());
    assert_eq!(driver.get("docs/hello.txt").await.unwrap(), data);
    let missing_meta = driver
        .metadata("docs/missing.txt")
        .await
        .expect_err("missing blob metadata should fail");
    assert_eq!(missing_meta.kind(), StorageErrorKind::NotFound);

    let meta = driver.metadata("docs/hello.txt").await.unwrap();
    assert_eq!(meta.size, u64::try_from(data.len()).unwrap());

    let unicode_path = "docs/space dir/中文+plus.txt";
    driver.put(unicode_path, b"encoded path").await.unwrap();
    assert_eq!(driver.get(unicode_path).await.unwrap(), b"encoded path");

    let mut full_stream = driver.get_stream("docs/hello.txt").await.unwrap();
    let mut full_body = Vec::new();
    full_stream.read_to_end(&mut full_body).await.unwrap();
    assert_eq!(full_body, data);

    let mut empty_range = driver
        .get_range("docs/hello.txt", 0, Some(0))
        .await
        .unwrap();
    let mut empty_range_body = Vec::new();
    empty_range
        .read_to_end(&mut empty_range_body)
        .await
        .unwrap();
    assert!(empty_range_body.is_empty());

    let mut range = driver
        .get_range("docs/hello.txt", 6, Some(5))
        .await
        .unwrap();
    let mut range_body = Vec::new();
    range.read_to_end(&mut range_body).await.unwrap();
    assert_eq!(range_body, b"azure");

    let mut tail = driver.get_range("docs/hello.txt", 12, None).await.unwrap();
    let mut tail_body = Vec::new();
    tail.read_to_end(&mut tail_body).await.unwrap();
    assert_eq!(tail_body, b"blob");

    driver
        .put("docs/copy-src.txt", b"copy payload")
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        driver.copy_object("docs/copy-src.txt", "docs/copy-dst.txt", Default::default()),
    )
    .await
    .expect("loopback Azure copy fallback should not exhaust SDK retries")
    .unwrap();
    assert_eq!(
        driver.get("docs/copy-dst.txt").await.unwrap(),
        b"copy payload"
    );

    let listed = driver.list_paths(Some("docs")).await.unwrap();
    assert!(listed.contains(&"docs/hello.txt".to_string()));
    assert!(listed.contains(&unicode_path.to_string()));
    assert!(listed.contains(&"docs/copy-src.txt".to_string()));
    assert!(listed.contains(&"docs/copy-dst.txt".to_string()));

    let missing_header_put = driver
        .presigned_put_request("direct/missing-header.bin", Duration::from_secs(300))
        .await
        .unwrap()
        .expect("azure presigned put");
    let missing_header_resp = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client")
        .put(&missing_header_put.url)
        .body("missing blob type".as_bytes().to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(missing_header_resp.status(), StatusCode::BAD_REQUEST);
    assert!(!driver.exists("direct/missing-header.bin").await.unwrap());

    let presigned_put = driver
        .presigned_put_request("direct/presigned.bin", Duration::from_secs(300))
        .await
        .unwrap()
        .expect("azure presigned put");
    assert_eq!(
        presigned_put.headers,
        std::collections::BTreeMap::from([("x-ms-blob-type".to_string(), "BlockBlob".to_string())])
    );
    let presigned_put_query: std::collections::HashMap<_, _> = url::Url::parse(&presigned_put.url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    assert_eq!(
        presigned_put_query.get("spr").map(String::as_str),
        Some("https,http")
    );
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let put_resp = presigned_put_request(&client, &presigned_put)
        .body("presigned body".as_bytes().to_vec())
        .send()
        .await
        .unwrap();
    assert!(
        put_resp.status().is_success(),
        "azure presigned put failed: {}",
        put_resp.status()
    );
    assert_eq!(
        driver.get("direct/presigned.bin").await.unwrap(),
        b"presigned body"
    );

    let presigned_get = driver
        .resolve_download_url(
            "direct/presigned.bin",
            Duration::from_secs(300),
            DirectDownloadOptions {
                allow_provider_response_headers: false,
                download_name: Some("下载 文件.txt".to_string()),
                require_download_name_match: false,
                response_cache_control: Some("private, max-age=0, must-revalidate".to_string()),
                response_content_disposition: Some(
                    "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E4%B8%8B%E8%BD%BD%20%E6%96%87%E4%BB%B6.txt".to_string(),
                ),
                response_content_type: Some("text/plain".to_string()),
            },
        )
        .await
        .unwrap()
        .expect("azure presigned get");
    let presigned_get_query: std::collections::HashMap<_, _> = url::Url::parse(&presigned_get.url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    assert_eq!(
        presigned_get_query.get("rscc").map(String::as_str),
        Some("private, max-age=0, must-revalidate")
    );
    assert_eq!(
        presigned_get_query.get("rscd").map(String::as_str),
        Some(
            "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E4%B8%8B%E8%BD%BD%20%E6%96%87%E4%BB%B6.txt"
        )
    );
    assert_eq!(
        presigned_get_query.get("rsct").map(String::as_str),
        Some("text/plain")
    );
    let get_resp = aster_forge_http::HttpClient::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(&presigned_get.url)
        .send()
        .await
        .unwrap();
    assert!(get_resp.status().is_success());
    assert_eq!(
        get_resp
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("private, max-age=0, must-revalidate")
    );
    assert_eq!(
        get_resp
            .headers()
            .get("content-disposition")
            .and_then(|value| value.to_str().ok()),
        Some(
            "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E4%B8%8B%E8%BD%BD%20%E6%96%87%E4%BB%B6.txt"
        )
    );
    assert_eq!(
        get_resp
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/plain")
    );
    assert_eq!(get_resp.bytes().await.unwrap().as_ref(), b"presigned body");

    // The same opaque object must download under the current logical name,
    // including after a rename, without rewriting the provider object.
    let opaque_path = "files/01a1a42f-b989-738f-9e1e-8cce58eb73ab";
    driver
        .put(opaque_path, b"named download body")
        .await
        .unwrap();
    let cache_control = "private, max-age=0, must-revalidate";
    for (disposition, filename) in [
        ("attachment", "报告 100%+计划.pdf"),
        ("attachment", "重命名后的报告.pdf"),
        ("inline", "预览 报告.pdf"),
    ] {
        let encoded_filename =
            percent_encoding::utf8_percent_encode(filename, percent_encoding::NON_ALPHANUMERIC);
        let content_disposition = format!("{disposition}; filename*=UTF-8''{encoded_filename}");
        let request = driver
            .resolve_download_url(
                opaque_path,
                Duration::from_secs(300),
                DirectDownloadOptions {
                    download_name: Some(filename.to_string()),
                    response_content_disposition: Some(content_disposition.clone()),
                    response_content_type: Some("application/pdf".to_string()),
                    response_cache_control: Some(cache_control.to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .expect("download with response overrides");
        let response = client.get(&request.url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-disposition"],
            content_disposition
        );
        assert_eq!(response.headers()["content-type"], "application/pdf");
        assert_eq!(response.headers()["cache-control"], cache_control);
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            b"named download body"
        );

        let response = client
            .get(&request.url)
            .header("Range", "bytes=0-4")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()["content-disposition"],
            content_disposition
        );
        assert_eq!(response.headers()["content-type"], "application/pdf");
        assert_eq!(response.headers()["cache-control"], cache_control);
        assert_eq!(response.headers()["content-range"], "bytes 0-4/19");
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"named");
    }

    let upload_id = driver
        .create_multipart_upload("multipart/assembled.bin")
        .await
        .unwrap();
    assert!(
        driver
            .list_uploaded_part_details("multipart/assembled.bin", &upload_id)
            .await
            .unwrap()
            .is_empty()
    );
    let part1_request = driver
        .presigned_upload_part_request(
            "multipart/assembled.bin",
            &upload_id,
            1,
            Duration::from_secs(300),
        )
        .await
        .unwrap();
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let part1_resp = presigned_put_request(&client, &part1_request)
        .body(b"hello ".to_vec())
        .send()
        .await
        .unwrap();
    assert!(
        part1_resp.status().is_success(),
        "azure presigned part upload failed: {}",
        part1_resp.status()
    );
    let part1_marker = url::Url::parse(&part1_request.url)
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "blockid")
        .map(|(_, value)| value.into_owned())
        .expect("blockid query parameter");
    let part2_marker = driver
        .upload_multipart_part("multipart/assembled.bin", &upload_id, 2, b"world")
        .await
        .unwrap();

    let uploaded_parts = driver
        .list_uploaded_part_details("multipart/assembled.bin", &upload_id)
        .await
        .unwrap();
    assert_eq!(
        uploaded_parts,
        vec![
            aster_drive_storage::UploadedMultipartPart {
                part_number: 1,
                size: 6,
            },
            aster_drive_storage::UploadedMultipartPart {
                part_number: 2,
                size: 5,
            },
        ]
    );

    driver
        .complete_multipart_upload(
            "multipart/assembled.bin",
            &upload_id,
            vec![(2, part2_marker), (1, part1_marker)],
        )
        .await
        .unwrap();
    assert_eq!(
        driver.get("multipart/assembled.bin").await.unwrap(),
        b"hello world"
    );
    assert!(
        driver
            .list_uploaded_part_details("multipart/assembled.bin", &upload_id)
            .await
            .unwrap()
            .is_empty()
    );

    let reader_path = "stream/reader.bin";
    let reader_size = 5_242_880_i64 + 17;
    driver
        .put_reader(
            reader_path,
            Box::new(tokio::io::repeat(b'Z').take(u64::try_from(reader_size).unwrap())),
            reader_size,
        )
        .await
        .unwrap();
    let reader_meta = driver.metadata(reader_path).await.unwrap();
    assert_eq!(reader_meta.size, u64::try_from(reader_size).unwrap());
    let reader_body = driver.get(reader_path).await.unwrap();
    assert_eq!(reader_body.len(), usize::try_from(reader_size).unwrap());
    assert!(reader_body.iter().all(|byte| *byte == b'Z'));

    driver
        .put_reader(
            "stream/single.bin",
            Box::new(std::io::Cursor::new(b"single block".to_vec())),
            12,
        )
        .await
        .unwrap();
    assert_eq!(
        driver.get("stream/single.bin").await.unwrap(),
        b"single block"
    );

    driver.delete("docs/hello.txt").await.unwrap();
    driver.delete("docs/hello.txt").await.unwrap();
    assert!(!driver.exists("docs/hello.txt").await.unwrap());
}

#[tokio::test]
async fn test_azure_blob_put_reader_length_boundaries_with_azurite() {
    let container = GenericImage::new(AZURITE_IMAGE, AZURITE_TAG)
        .with_exposed_port(IntoContainerPort::tcp(AZURITE_BLOB_PORT))
        .with_cmd(vec![
            "azurite-blob",
            "--blobHost",
            "0.0.0.0",
            "--blobPort",
            "10000",
        ])
        .start()
        .await
        .expect("failed to start azurite container");

    let port = container
        .get_host_port_ipv4(IntoContainerPort::tcp(AZURITE_BLOB_PORT))
        .await
        .expect("resolve mapped azurite port");
    let endpoint = format!("http://127.0.0.1:{port}/{AZURITE_ACCOUNT}");
    let container_name = unique_container_name();
    wait_for_azurite_container(&endpoint, &container_name).await;

    let driver = azure_driver(&endpoint, &container_name, "boundaries");

    driver
        .put_reader("empty.bin", Box::new(tokio::io::empty()), 0)
        .await
        .unwrap();
    assert_eq!(driver.metadata("empty.bin").await.unwrap().size, 0);
    assert!(driver.get("empty.bin").await.unwrap().is_empty());

    let short_error = driver
        .put_reader("short.bin", Box::new(tokio::io::empty()), 1)
        .await
        .expect_err("short stream should fail");
    assert_eq!(short_error.kind(), StorageErrorKind::Precondition);
    assert!(!driver.exists("short.bin").await.unwrap());

    let long_error = driver
        .put_reader(
            "long.bin",
            Box::new(std::io::Cursor::new(b"XYZ".to_vec())),
            2,
        )
        .await
        .expect_err("long stream should fail");
    assert_eq!(long_error.kind(), StorageErrorKind::Precondition);
    assert!(!driver.exists("long.bin").await.unwrap());

    driver
        .put("replace.bin", b"previous version")
        .await
        .unwrap();
    let replace_error = driver
        .put_reader(
            "replace.bin",
            Box::new(std::io::Cursor::new(b"XYZ".to_vec())),
            2,
        )
        .await
        .expect_err("oversized stream over an existing blob should fail");
    assert_eq!(replace_error.kind(), StorageErrorKind::Precondition);
    assert_eq!(
        driver.get("replace.bin").await.unwrap(),
        b"previous version"
    );

    driver
        .put_reader(
            "long.bin",
            Box::new(std::io::Cursor::new(b"valid".to_vec())),
            5,
        )
        .await
        .expect("same-key retry after abort should succeed");
    assert_eq!(driver.get("long.bin").await.unwrap(), b"valid");
    assert!(
        driver
            .list_paths(None)
            .await
            .unwrap()
            .iter()
            .all(|path| !path.contains(".aster-attempt-")),
        "provider-atomic Azure uploads must not create a second staging blob"
    );

    let upload_id = driver
        .create_multipart_upload("multipart/reader.bin")
        .await
        .unwrap();
    let part_error = driver
        .upload_multipart_part_reader(
            "multipart/reader.bin",
            &upload_id,
            1,
            Box::new(tokio::io::empty()),
            2,
        )
        .await
        .expect_err("short multipart reader should fail");
    assert!(
        matches!(
            part_error.kind(),
            StorageErrorKind::Transient | StorageErrorKind::Misconfigured
        ),
        "unexpected multipart reader error kind: {:?}",
        part_error.kind()
    );

    let marker = driver
        .upload_multipart_part_reader(
            "multipart/reader.bin",
            &upload_id,
            2,
            Box::new(tokio::io::repeat(b'Q').take(2)),
            2,
        )
        .await
        .expect("exact-size multipart reader should succeed");
    let decoded_marker = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(marker)
            .unwrap(),
    )
    .unwrap();
    assert!(decoded_marker.starts_with("aster-"));
    assert!(decoded_marker.ends_with("-part-0000000002"));
}

/// Read one HTTP request up to the end of its headers.
async fn read_request_head(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream
            .read(&mut chunk)
            .await
            .expect("capture listener should read the request");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn test_azure_blob_server_get_targets_configured_host_with_sas_query() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("capture listener should bind");
    let port = listener.local_addr().unwrap().port();
    let endpoint = format!("http://127.0.0.1:{port}/{AZURITE_ACCOUNT}");

    let capture = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("capture accept");
        let request = read_request_head(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
            .await
            .expect("capture listener should answer");
        request
    });

    let driver = AzureBlobDriver::new(
        AzureBlobDriverConfig {
            endpoint,
            container: "capture".into(),
            download_delivery: aster_drive::storage::drivers::azure_blob::cdn::AzureBlobDownloadDelivery::AzureFrontDoorSas,
            download_base_url: "https://downloads.example.test".into(),
            azure_cdn_cache_max_age_seconds: 300,
            ..Default::default()
        },
        AzureBlobStaticCredentials { account_name: AZURITE_ACCOUNT.into(), account_key: AZURITE_ACCOUNT_KEY.into() },
    ).unwrap();
    let body = driver.get("docs/space dir/文件+plus.txt").await.unwrap();
    assert_eq!(body, b"hello");
    let request = capture.await.unwrap();
    let (request_line, headers) = request.split_once("\r\n").expect("request head");
    assert!(
        request_line.starts_with("GET /devstoreaccount1/capture/docs/space%20dir/"),
        "request line should address the configured endpoint host and percent-encode the blob path: {request_line}"
    );
    assert!(
        request_line.contains("%E6%96%87%E4%BB%B6%2Bplus%2Etxt?"),
        "blob path Unicode must stay encoded in the request line: {request_line}"
    );
    assert!(
        request_line.contains("sp=r"),
        "relay GET must stay read-only: {request_line}"
    );
    assert!(
        request_line.contains("sr=b"),
        "relay GET must address the blob resource: {request_line}"
    );
    assert!(
        request_line.contains("sig="),
        "relay GET must be SAS-authenticated: {request_line}"
    );
    assert!(
        !request_line.contains("rscc="),
        "relay GET must not carry download-only response-header overrides"
    );
    assert!(
        !request_line.contains("rscd="),
        "relay GET must not carry download-only response-header overrides"
    );
    assert!(
        !request_line.contains("rsct="),
        "relay GET must not carry download-only response-header overrides"
    );
    let lowered = headers.to_ascii_lowercase();
    assert!(
        lowered.contains(&format!("host: 127.0.0.1:{port}\r\n")),
        "request must target the configured host, headers: {headers}"
    );
    assert!(
        !lowered.contains("authorization:"),
        "relay GET must authenticate through the signed query instead of a header credential"
    );
    assert!(
        !request.contains(AZURITE_ACCOUNT_KEY),
        "the account key must never appear in the outgoing request"
    );
}

#[tokio::test]
async fn test_azure_blob_server_get_does_not_follow_redirects() {
    let redirect_target = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("redirect target should bind");
    let target_port = redirect_target.local_addr().unwrap().port();
    let followed = Arc::new(AtomicBool::new(false));
    let followed_flag = followed.clone();
    tokio::spawn(async move {
        while let Ok((_, _)) = redirect_target.accept().await {
            followed_flag.store(true, Ordering::SeqCst);
        }
    });

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("redirecting listener should bind");
    let port = listener.local_addr().unwrap().port();
    let endpoint = format!("http://127.0.0.1:{port}/{AZURITE_ACCOUNT}");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = read_request_head(&mut stream).await;
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/leak\r\nContent-Length: 0\r\n\r\n"
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let driver = azure_driver(&endpoint, "capture", "");
    driver
        .get("docs/redirect.txt")
        .await
        .expect_err("a 302 answer must surface as a driver error");
    // Give an (incorrect) redirect-following implementation time to fire.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !followed.load(Ordering::SeqCst),
        "the Azure SDK client must not follow redirects: the signed URL would be re-sent to the redirect target"
    );
}

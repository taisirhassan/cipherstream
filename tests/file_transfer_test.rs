use tokio::fs;
use tokio::io::AsyncWriteExt;

// This test verifies we can create the components a file transfer needs
#[tokio::test]
async fn test_file_transfer_setup() -> cipherstream::DomainResult<()> {
    println!("Starting file transfer test (simplified)");

    // Use high ports to avoid conflicts
    let _receiver_port = 45678;

    // Set up temporary directories
    let temp_dir_sender = tempfile::tempdir()?;

    // Create a small test file
    let test_file_content = "Test content";
    let test_file_path = temp_dir_sender.path().join("test_file.txt");
    let mut file = fs::File::create(&test_file_path).await?;
    file.write_all(test_file_content.as_bytes()).await?;
    file.flush().await?;

    println!("Created test file at: {}", test_file_path.display());

    // Create application config
    let data_dir = temp_dir_sender.path().join("data");
    let config = cipherstream::AppConfig {
        default_port: _receiver_port,
        data_directory: data_dir.display().to_string(),
        download_directory: data_dir.join("downloads").display().to_string(),
        ..Default::default()
    };

    // Initialize application service. In memory, whatever the environment says:
    // it could name a database that is really in use.
    let repositories = cipherstream::RepositoryBuilder::in_memory();
    let _app_service = cipherstream::ApplicationService::with_repositories(config, repositories)?;

    println!("Successfully initialized new modular architecture components");

    // Test crypto functionality
    let key = cipherstream::crypto::generate_key()?;
    let encrypted = cipherstream::crypto::encrypt(test_file_content.as_bytes(), &key)?;
    let decrypted = cipherstream::crypto::decrypt(&encrypted, &key)?;
    assert_eq!(decrypted, test_file_content.as_bytes());

    println!("Crypto functionality verified");

    // Test passing means we were able to set up the new architecture components
    println!("File transfer test setup completed successfully with new architecture");
    Ok(())
}

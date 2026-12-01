use anyhow::Result;
use anyhow::anyhow;
use dprint_core::async_runtime::async_trait;
use std::cell::RefCell;
use std::collections::HashMap;
use url::Url;

use crate::environment::DownloadOptions;
use crate::environment::DownloadedFile;
use crate::utils::FileDownloader;
use crate::utils::get_bytes_hash;

type CachedDownloadResult = Result<Option<DownloadedFile>, String>;

/// What a result depends on, including what makes a request fail.
#[derive(PartialEq, Eq, Hash)]
struct CachedDownloadKey {
  url: String,
  auth_hash: Option<u64>,
  proxy: String,
  cache_validators: String,
  https_only: bool,
  max_size: Option<usize>,
}

pub struct CachedDownloader<TInner: FileDownloader> {
  inner: TInner,
  results: RefCell<HashMap<CachedDownloadKey, CachedDownloadResult>>,
}

impl<TInner: FileDownloader> CachedDownloader<TInner> {
  pub fn new(inner: TInner) -> Self {
    Self {
      inner,
      results: Default::default(),
    }
  }
}

#[async_trait(?Send)]
impl<TInner: FileDownloader> FileDownloader for CachedDownloader<TInner> {
  async fn download_file_no_redirects(&self, url: &Url, options: DownloadOptions<'_>) -> Result<Option<DownloadedFile>> {
    let key = CachedDownloadKey {
      url: url.to_string(),
      auth_hash: options.auth.map(|s| get_bytes_hash(s.as_bytes())),
      proxy: format!("{:?}", options.proxy),
      cache_validators: format!("{:?}", options.cache_validators),
      https_only: options.https_only,
      max_size: options.max_size,
    };
    {
      if let Some(result) = self.results.borrow().get(&key) {
        return match result {
          Ok(result) => Ok(result.clone()),
          Err(err) => Err(anyhow!("{:#}", err)),
        };
      }
    }
    let result = self.inner.download_file_no_redirects(url, options).await;
    self.results.borrow_mut().insert(
      key,
      match &result {
        Ok(result) => Ok(result.clone()),
        Err(err) => Err(format!("{:#}", err)),
      },
    );
    result
  }
}

#[cfg(test)]
mod test {
  use super::*;
  use crate::environment::TestEnvironmentBuilder;
  use crate::utils::Downloader;

  #[test]
  fn should_download_and_cache() {
    let mut builder = TestEnvironmentBuilder::new();
    let exists_url = Url::parse("http://localhost/test.txt").unwrap();
    let not_exists_url = Url::parse("http://localhost/non-existent.txt").unwrap();
    let environment = builder.add_remote_file(exists_url.as_str(), "1").build();
    environment.clone().run_in_runtime(async move {
      let downloader = CachedDownloader::new(Downloader::for_testing(&environment));

      // should cache when not exists
      assert!(
        downloader
          .download_file_no_redirects(&not_exists_url, DownloadOptions::default())
          .await
          .as_ref()
          .unwrap()
          .is_none()
      );
      environment.add_remote_file_bytes(not_exists_url.as_str(), Vec::new());
      assert!(
        downloader
          .download_file_no_redirects(&not_exists_url, DownloadOptions::default())
          .await
          .as_ref()
          .unwrap()
          .is_none()
      );

      // should get data and have it cached
      assert_eq!(
        downloader
          .download_file_no_redirects(&exists_url, DownloadOptions::default())
          .await
          .as_ref()
          .unwrap()
          .as_ref()
          .unwrap()
          .content,
        "1".as_bytes()
      );
      environment.add_remote_file_bytes(exists_url.as_str(), Vec::new());
      assert_eq!(
        downloader
          .download_file_no_redirects(&exists_url, DownloadOptions::default())
          .await
          .as_ref()
          .unwrap()
          .as_ref()
          .unwrap()
          .content,
        "1".as_bytes()
      );
    });
  }

  #[test]
  fn should_follow_cached_redirect() {
    let mut builder = TestEnvironmentBuilder::new();
    let url = Url::parse("https://example.com/redirect").unwrap();
    let target = "https://other.com/file";
    let environment = builder.add_remote_file(target, "1").build();
    environment.add_remote_file_redirect(url.as_str(), target);
    environment.clone().run_in_runtime(async move {
      let downloader = CachedDownloader::new(Downloader::for_testing(&environment));
      for _ in 0..2 {
        let (final_url, file) = downloader.download_file(&url, DownloadOptions::default()).await.unwrap();
        assert_eq!(final_url.as_str(), target);
        assert_eq!(file.unwrap().content, "1".as_bytes());
      }
      assert_eq!(environment.remote_file_request_count(url.as_str()), 1);
      assert_eq!(environment.remote_file_request_count(target), 1);

      // a redirect to what's not allowed errors each time
      environment.set_env_var("DPRINT_ALLOWED_HOSTS", Some("example.com"));
      let downloader = CachedDownloader::new(Downloader::for_testing(&environment));
      for _ in 0..2 {
        let err = downloader.download_file(&url, DownloadOptions::default()).await.err().unwrap();
        assert!(err.to_string().ends_with("other.com is not in DPRINT_ALLOWED_HOSTS."), "{}", err);
      }
      assert_eq!(environment.remote_file_request_count(target), 1);
    });
  }

  #[test]
  fn should_not_use_result_cached_without_restrictions() {
    let mut builder = TestEnvironmentBuilder::new();
    let url = Url::parse("http://localhost/test.txt").unwrap();
    let environment = builder.add_remote_file(url.as_str(), "12").build();
    environment.clone().run_in_runtime(async move {
      let downloader = CachedDownloader::new(Downloader::for_testing(&environment));
      let https_only = DownloadOptions {
        https_only: true,
        ..Default::default()
      };
      let max_size = DownloadOptions {
        max_size: Some(1),
        ..Default::default()
      };
      assert!(downloader.download_file_no_redirects(&url, DownloadOptions::default()).await.is_ok());
      for options in [https_only, max_size] {
        assert!(downloader.download_file_no_redirects(&url, options).await.is_err(), "{:?}", options);
      }
    });
  }

  #[test]
  fn should_cache_per_proxy() {
    let mut builder = TestEnvironmentBuilder::new();
    let url = Url::parse("http://localhost/test.txt").unwrap();
    let environment = builder.add_remote_file(url.as_str(), "1").build();
    environment.clone().run_in_runtime(async move {
      let downloader = CachedDownloader::new(Downloader::for_testing(&environment));
      let with_proxy = DownloadOptions {
        proxy: crate::environment::DownloadProxy::Url("http://proxy:8080"),
        ..Default::default()
      };

      downloader.download_file_no_redirects(&url, with_proxy).await.unwrap().unwrap();
      downloader.download_file_no_redirects(&url, with_proxy).await.unwrap().unwrap();
      assert_eq!(environment.remote_file_request_count(url.as_str()), 1);
      downloader.download_file_no_redirects(&url, DownloadOptions::default()).await.unwrap().unwrap();
      assert_eq!(environment.remote_file_request_count(url.as_str()), 2);
    });
  }

  #[test]
  fn should_cache_per_auth() {
    // entries for the same URL with different auth must not collide:
    // a no-auth lookup mustn't return the auth'd response (or vice versa).
    let mut builder = TestEnvironmentBuilder::new();
    let url = Url::parse("http://localhost/test.txt").unwrap();
    let environment = builder.add_remote_file(url.as_str(), "1").build();
    environment.clone().run_in_runtime(async move {
      let downloader = CachedDownloader::new(Downloader::for_testing(&environment));
      let bearer = DownloadOptions {
        auth: Some("Bearer T"),
        ..Default::default()
      };

      let with_auth = downloader.download_file_no_redirects(&url, bearer).await.unwrap().unwrap();
      assert_eq!(with_auth.content, "1".as_bytes());

      let no_auth = downloader.download_file_no_redirects(&url, DownloadOptions::default()).await.unwrap().unwrap();
      assert_eq!(no_auth.content, "1".as_bytes());

      // second auth'd call should be served from cache — swap the underlying
      // file and assert the cached body is still returned
      environment.add_remote_file_bytes(url.as_str(), b"changed".to_vec());
      let with_auth_again = downloader.download_file_no_redirects(&url, bearer).await.unwrap().unwrap();
      assert_eq!(with_auth_again.content, "1".as_bytes());
    });
  }
}

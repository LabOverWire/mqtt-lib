use std::fmt::Debug;
use std::future::Future;
use std::time::Duration;

const ATTEMPTS: u32 = 50;
const DELAY: Duration = Duration::from_millis(100);

pub async fn until_bound<T, E, F, Fut>(mut bind: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
    E: Debug,
{
    let mut attempt = 1;
    loop {
        match bind().await {
            Ok(bound) => return bound,
            Err(error) if attempt == ATTEMPTS => {
                panic!("still not bound after {attempt} attempts: {error:?}")
            }
            Err(_) => {
                attempt += 1;
                tokio::time::sleep(DELAY).await;
            }
        }
    }
}

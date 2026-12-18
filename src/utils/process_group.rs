use std::time::{Duration, Instant};

pub async fn wait_for_exit(process_group_id: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let is_empty = unsafe {
            while libc::waitpid(-process_group_id, std::ptr::null_mut(), libc::WNOHANG) > 0 {}
            libc::killpg(process_group_id, 0) != 0
        };
        if is_empty {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

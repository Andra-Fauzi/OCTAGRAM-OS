// libLLVM and rustc keep their thread pools, caches and diagnostics behind
// std::mutex, std::condition_variable and std::once_flag. Linking this probe
// answers "can a threaded C++ program build against this runtime?" without
// waiting for the real LLVM build, and it never blocks.
#include <condition_variable>
#include <mutex>
#include <sys/syscall.h>
#include <thread>
#include <unistd.h>

static std::mutex global_mutex;
static std::condition_variable global_condition;
static std::once_flag once;
static int initialised;

static void initialise()
{
    std::lock_guard<std::mutex> guard(global_mutex);
    initialised++;
}

int main()
{
    std::call_once(once, initialise);
    {
        std::unique_lock<std::mutex> lock(global_mutex);
        global_condition.notify_one();
        global_condition.notify_all();
        lock.unlock();
    }

    // Taking the address forces libc++'s out-of-line wait() member into the
    // link; the probe never calls it, so nothing blocks.
    void (std::condition_variable::*wait_member)(std::unique_lock<std::mutex> &) =
        &std::condition_variable::wait;
    (void)wait_member;

    if (global_mutex.try_lock()) {
        global_mutex.unlock();
    }

    // libLLVM's Unix/Threading.inc reports the thread id with the raw syscall
    // number, so the header must expose __NR_gettid as well as SYS_gettid.
    long thread_id = syscall(__NR_gettid);
    if (thread_id >= 0) {
        initialised++;
    }

    // ThreadPool and hardware_concurrency() also need std::thread, whose
    // libc++ object pulls pthread_create out of libc.a.
    if (std::thread::hardware_concurrency() == 0) {
        return 2;
    }

    return initialised == 2 ? 0 : 1;
}

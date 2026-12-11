/* Linux TCP receive timestamps for the fixed Node provider. Only poll while a
 * read is pending. The duplicated descriptor keeps its socket alive until the
 * promise settles, even if the JS socket closes in the meantime. */
#include <node_api.h>
#include <uv.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

struct pending {
    uv_poll_t watcher;
    napi_env env;
    napi_deferred done;
    napi_async_context context;
    napi_ref resource;
    int fd, flags;
    size_t size;
};

static void reject(struct pending *p, const char *message) {
    napi_value text, error;
    napi_create_string_utf8(p->env, message, NAPI_AUTO_LENGTH, &text);
    napi_create_error(p->env, NULL, text, &error);
    napi_reject_deferred(p->env, p->done, error);
}

static void release_buffer(napi_env env, void *bytes, void *hint) {
    (void)env;
    (void)hint;
    free(bytes);
}

/* Return zero only when the requesting coroutine must wait for socket data. */
static int receive(struct pending *p) {
    void *bytes = malloc(p->size);
    if (!bytes) {
        reject(p, "cannot allocate TCP receive buffer");
        return 1;
    }
    struct iovec data = {bytes, p->size};
    union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(struct timespec))]; } control;
    struct msghdr msg = {.msg_iov = &data, .msg_iovlen = 1,
                         .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes)};
    ssize_t n;
    do { n = recvmsg(p->fd, &msg, MSG_DONTWAIT | p->flags); } while (n < 0 && errno == EINTR);
    if (n < 0) {
        int err = errno;
        free(bytes);
        if (err == EAGAIN || err == EWOULDBLOCK) return 0;
        reject(p, strerror(err));
        return 1;
    }
    uint64_t stamp = 0;
    for (struct cmsghdr *c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
        if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_TIMESTAMPNS &&
            c->cmsg_len >= CMSG_LEN(sizeof(struct timespec))) {
            struct timespec when;
            memcpy(&when, CMSG_DATA(c), sizeof(when));
            stamp = (uint64_t)when.tv_sec * 1000000000 + when.tv_nsec;
        }
    }
    if (n && (!stamp || (msg.msg_flags & MSG_CTRUNC))) {
        free(bytes);
        reject(p, "missing kernel TCP receive timestamp");
        return 1;
    }
    napi_value result, buffer, ns;
    napi_create_external_buffer(p->env, (size_t)n, bytes, release_buffer, NULL, &buffer);
    napi_create_bigint_uint64(p->env, stamp, &ns);
    napi_create_array_with_length(p->env, 2, &result);
    napi_set_element(p->env, result, 0, buffer);
    napi_set_element(p->env, result, 1, ns);
    napi_resolve_deferred(p->env, p->done, result);
    return 1;
}

static void closed(uv_handle_t *handle) {
    struct pending *p = handle->data;
    close(p->fd);
    free(p);
}

static void readable(uv_poll_t *watcher, int status, int events) {
    (void)events;
    struct pending *p = watcher->data;
    napi_handle_scope scope;
    napi_open_handle_scope(p->env, &scope);
    /* A libuv callback is outside Node's JS callback scope. Run promise
     * continuations when this socket becomes readable, even on an idle loop. */
    napi_value resource;
    napi_callback_scope callback;
    napi_get_reference_value(p->env, p->resource, &resource);
    napi_open_callback_scope(p->env, resource, p->context, &callback);
    int finished = status < 0;
    if (finished) reject(p, uv_strerror(status));
    else finished = receive(p);
    if (finished) {
        uv_poll_stop(watcher);
        uv_close((uv_handle_t *)watcher, closed);
    }
    napi_close_callback_scope(p->env, callback);
    if (finished) {
        napi_async_destroy(p->env, p->context);
        napi_delete_reference(p->env, p->resource);
    }
    napi_close_handle_scope(p->env, scope);
}

static napi_value read_tcp(napi_env env, napi_callback_info info) {
    size_t argc = 3;
    napi_value args[3], promise;
    int fd;
    bool peek = false;
    uint32_t size;
    napi_get_cb_info(env, info, &argc, args, NULL, NULL);
    if (argc < 2 || (argc == 3 && napi_get_value_bool(env, args[2], &peek) != napi_ok) ||
        napi_get_value_int32(env, args[0], &fd) != napi_ok ||
        napi_get_value_uint32(env, args[1], &size) != napi_ok || !size || size > 128 * 1024) {
        napi_throw_type_error(env, NULL, "read needs a socket fd and a size in 1..131072");
        return NULL;
    }
    struct pending immediate = {.env = env, .fd = fd, .size = size, .flags = peek ? MSG_PEEK : 0};
    napi_create_promise(env, &immediate.done, &promise);
    if (receive(&immediate)) return promise;
    struct pending *p = malloc(sizeof(*p));
    if (!p) { reject(&immediate, "cannot allocate TCP poll"); return promise; }
    *p = immediate;
    p->fd = fcntl(fd, F_DUPFD_CLOEXEC, 0);
    if (p->fd < 0) { reject(p, strerror(errno)); free(p); return promise; }
    uv_loop_t *loop;
    napi_get_uv_event_loop(env, &loop);
    int rc = uv_poll_init_socket(loop, &p->watcher, p->fd);
    if (rc < 0) { reject(p, uv_strerror(rc)); close(p->fd); free(p); return promise; }
    napi_value resource, name;
    napi_create_object(env, &resource);
    napi_create_string_utf8(env, "fixed TCP read", NAPI_AUTO_LENGTH, &name);
    napi_create_reference(env, resource, 1, &p->resource);
    napi_async_init(env, resource, name, &p->context);
    p->watcher.data = p;
    rc = uv_poll_start(&p->watcher, UV_READABLE, readable);
    if (rc < 0) {
        reject(p, uv_strerror(rc));
        napi_async_destroy(env, p->context);
        napi_delete_reference(env, p->resource);
        uv_close((uv_handle_t *)&p->watcher, closed);
    }
    return promise;
}

/* For an empty Node write queue, timestamp a successful kernel write in the
 * calling turn. A partial write leaves the unsent suffix to Node's writable poll. */
static napi_value try_send(napi_env env, napi_callback_info info) {
    size_t argc = 2, size;
    napi_value args[2], result;
    int fd;
    void *bytes;
    napi_get_cb_info(env, info, &argc, args, NULL, NULL);
    if (argc != 2 || napi_get_value_int32(env, args[0], &fd) != napi_ok ||
        napi_get_buffer_info(env, args[1], &bytes, &size) != napi_ok) {
        napi_throw_type_error(env, NULL, "trySend needs a TCP socket and a buffer");
        return NULL;
    }
    ssize_t n;
    do { n = send(fd, bytes, size, MSG_DONTWAIT | MSG_NOSIGNAL); } while (n < 0 && errno == EINTR);
    if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) n = 0;
    if (n < 0) { napi_throw_error(env, NULL, strerror(errno)); return NULL; }
    napi_create_double(env, (double)n, &result);
    return result;
}

static napi_value realtime(napi_env env, napi_callback_info info) {
    (void)info;
    struct timespec t;
    clock_gettime(CLOCK_REALTIME, &t);
    napi_value ns;
    napi_create_bigint_uint64(env, (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec, &ns);
    return ns;
}

// Wake an idle or partial request on shutdown. Full requests can still finish
// writing their frames and sending their delivery receipts to the encoder.
static napi_value stop_reading(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value arg, result;
    int fd;
    napi_get_cb_info(env, info, &argc, &arg, NULL, NULL);
    if (argc != 1 || napi_get_value_int32(env, arg, &fd) != napi_ok) {
        napi_throw_type_error(env, NULL, "stopReading needs a socket fd");
        return NULL;
    }
    shutdown(fd, SHUT_RD);
    napi_get_undefined(env, &result);
    return result;
}

NAPI_MODULE_INIT() {
    napi_value read, now, stop, send;
    napi_create_function(env, "read", NAPI_AUTO_LENGTH, read_tcp, NULL, &read);
    napi_create_function(env, "realtime", NAPI_AUTO_LENGTH, realtime, NULL, &now);
    napi_set_named_property(env, exports, "read", read);
    napi_set_named_property(env, exports, "realtime", now);
    napi_create_function(env, "stopReading", NAPI_AUTO_LENGTH, stop_reading, NULL, &stop);
    napi_set_named_property(env, exports, "stopReading", stop);
    napi_create_function(env, "trySend", NAPI_AUTO_LENGTH, try_send, NULL, &send);
    napi_set_named_property(env, exports, "trySend", send);
    return exports;
}

/* gbmshare: dma-bufs from GBM, shared between two processes (docs/gpu.md,
 * "Real apps"). The parent makes two linear buffers on the render node
 * (Zink on Venus), writes a pattern of its own into each through a
 * mapping, and sends their fds to a child over a socket, with a render
 * node it opened for the child and closes at once (as Xwayland answers
 * DRI3Open). The child makes its GBM device on that render node, imports
 * both buffers and checks each one's pattern through a mapping. What
 * Firefox does with its WebGL and canvas frames, and video, between its
 * processes; and what Mesa's GLX on DRI3 does with Xwayland's buffers.
 *
 * Prints "gbmshare ok" and exits 0, or says what failed.
 */
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

struct gbm_device;
struct gbm_bo;
struct gbm_device *gbm_create_device(int fd);
struct gbm_bo *gbm_bo_create(struct gbm_device *, uint32_t, uint32_t, uint32_t, uint32_t);
struct gbm_import_fd_data { int fd; uint32_t width, height, stride, format; };
struct gbm_bo *gbm_bo_import(struct gbm_device *, uint32_t, void *, uint32_t);
int gbm_bo_get_fd(struct gbm_bo *);
uint32_t gbm_bo_get_stride(struct gbm_bo *);
void *gbm_bo_map(struct gbm_bo *, uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t flags, uint32_t *stride, void **map_data);
void gbm_bo_unmap(struct gbm_bo *, void *map_data);

#define ARGB8888 0x34325241u
#define USE_RENDERING 4u
#define USE_LINEAR 16u
#define IMPORT_FD 0x5503u
#define MAP_READ 1u
#define MAP_WRITE 2u
enum { W = 64, H = 32, BUFS = 2 };

/* Buffer `k`'s pattern: each buffer its own, so an import that finds the
 * wrong buffer shows. */
static uint32_t pattern(int k, int x, int y) { return 0xff000000u | (uint32_t)(x * 4) << 16 | (uint32_t)(y * 8) << 8 | (k ? 0xa5 : 0x5a); }

static int render_node(void) { return open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC); }

static int child(int sock) {
   char byte = 0;
   uint32_t strides[BUFS];
   struct iovec iov = { strides, sizeof strides };
   union { struct cmsghdr h; char buf[CMSG_SPACE((1 + BUFS) * sizeof(int))]; } c;
   struct msghdr msg = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = c.buf, .msg_controllen = sizeof c.buf };
   struct cmsghdr *h;
   if (recvmsg(sock, &msg, 0) != sizeof strides || !(h = CMSG_FIRSTHDR(&msg)) || h->cmsg_len != CMSG_LEN((1 + BUFS) * sizeof(int))) {
      printf("child: no fds\n");
      return 1;
   }
   int fds[1 + BUFS];
   memcpy(fds, CMSG_DATA(h), sizeof fds);
   /* The render node, as itself: libdrm's drmGetDevice2 knows it by its
    * device number. */
   struct stat st;
   if (fstat(fds[0], &st) || !S_ISCHR(st.st_mode) || major(st.st_rdev) != 226 || minor(st.st_rdev) != 128) {
      printf("child: the render node received is %u:%u, mode %o\n", major(st.st_rdev), minor(st.st_rdev), st.st_mode);
      return 1;
   }
   struct gbm_device *d = gbm_create_device(fds[0]);
   if (!d) { printf("child: no device\n"); return 1; }
   for (int k = 0; k < BUFS; k++) {
      struct gbm_import_fd_data in = { fds[1 + k], W, H, strides[k], ARGB8888 };
      struct gbm_bo *bo = gbm_bo_import(d, IMPORT_FD, &in, USE_RENDERING);
      if (!bo) { printf("child: import %d failed\n", k); return 1; }
      uint32_t mstride;
      void *data = NULL;
      uint8_t *p = gbm_bo_map(bo, 0, 0, W, H, MAP_READ, &mstride, &data);
      if (!p) { printf("child: map %d failed\n", k); return 1; }
      for (int y = 0; y < H; y++)
         for (int x = 0; x < W; x++) {
            uint32_t v;
            memcpy(&v, p + y * mstride + x * 4, 4);
            if (v != pattern(k, x, y)) { printf("child: buffer %d: pixel %d,%d is %08x, not %08x\n", k, x, y, v, pattern(k, x, y)); return 1; }
         }
      gbm_bo_unmap(bo, data);
   }
   (void)write(sock, &byte, 0);
   return 0;
}

int main(void) {
   int sv[2];
   if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv)) { perror("socketpair"); return 1; }
   /* The child before any GPU state, so nothing of it is inherited. */
   pid_t pid = fork();
   if (pid == 0) {
      close(sv[0]);
      int status = child(sv[1]);
      fflush(stdout);
      _exit(status);
   }
   close(sv[1]);
   int node = render_node();
   struct gbm_device *d = node < 0 ? NULL : gbm_create_device(node);
   if (!d) { printf("no device\n"); return 1; }
   int fds[1 + BUFS];
   uint32_t strides[BUFS];
   for (int k = 0; k < BUFS; k++) {
      struct gbm_bo *bo = gbm_bo_create(d, W, H, ARGB8888, USE_RENDERING | USE_LINEAR);
      if (!bo) { printf("gbm_bo_create failed\n"); return 1; }
      uint32_t mstride;
      void *data = NULL;
      uint8_t *p = gbm_bo_map(bo, 0, 0, W, H, MAP_WRITE, &mstride, &data);
      if (!p) { printf("map failed\n"); return 1; }
      for (int y = 0; y < H; y++)
         for (int x = 0; x < W; x++) {
            uint32_t v = pattern(k, x, y);
            memcpy(p + y * mstride + x * 4, &v, 4);
         }
      gbm_bo_unmap(bo, data);
      fds[1 + k] = gbm_bo_get_fd(bo);
      strides[k] = gbm_bo_get_stride(bo);
      if (fds[1 + k] < 0) { printf("gbm_bo_get_fd failed\n"); return 1; }
   }
   /* A render node of the child's own, as DRI3Open's: closed here as soon
    * as it's sent. */
   fds[0] = render_node();
   if (fds[0] < 0) { perror("open"); return 1; }
   struct iovec iov = { strides, sizeof strides };
   union { struct cmsghdr h; char buf[CMSG_SPACE(sizeof fds)]; } c;
   struct msghdr msg = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = c.buf, .msg_controllen = sizeof c.buf };
   struct cmsghdr *h = CMSG_FIRSTHDR(&msg);
   h->cmsg_level = SOL_SOCKET;
   h->cmsg_type = SCM_RIGHTS;
   h->cmsg_len = CMSG_LEN(sizeof fds);
   memcpy(CMSG_DATA(h), fds, sizeof fds);
   if (sendmsg(sv[0], &msg, 0) != sizeof strides) { perror("sendmsg"); return 1; }
   close(fds[0]);
   int status;
   waitpid(pid, &status, 0);
   if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) { printf("child failed\n"); return 1; }
   printf("gbmshare ok: %d buffers %dx%d, strides %u %u, and a render node\n", BUFS, W, H, strides[0], strides[1]);
   return 0;
}

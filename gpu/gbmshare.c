/* gbmshare: a dma-buf from GBM, shared between two processes (docs/gpu.md,
 * "Real apps"). The parent makes a linear buffer on the render node (Zink
 * on Venus), writes a pattern into it through a mapping, and sends its fd
 * to a child over a socket; the child, on a GBM device of its own, imports
 * it and checks the pattern through a mapping. What Firefox does with its
 * WebGL and canvas frames, and video, between its processes.
 *
 * Prints "gbmshare ok" and exits 0, or says what failed.
 */
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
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
enum { W = 64, H = 32 };

static uint32_t pattern(int x, int y) { return 0xff000000u | (uint32_t)(x * 4) << 16 | (uint32_t)(y * 8) << 8 | 0x5a; }

static struct gbm_device *device(void) {
   int fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
   return fd < 0 ? NULL : gbm_create_device(fd);
}

static int child(int sock) {
   char byte;
   uint32_t stride;
   struct iovec iov = { &stride, sizeof stride };
   union { struct cmsghdr h; char buf[CMSG_SPACE(sizeof(int))]; } c;
   struct msghdr msg = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = c.buf, .msg_controllen = sizeof c.buf };
   if (recvmsg(sock, &msg, 0) != sizeof stride || !CMSG_FIRSTHDR(&msg)) { printf("child: no fd\n"); return 1; }
   int fd;
   memcpy(&fd, CMSG_DATA(CMSG_FIRSTHDR(&msg)), sizeof fd);
   struct gbm_device *d = device();
   if (!d) { printf("child: no device\n"); return 1; }
   struct gbm_import_fd_data in = { fd, W, H, stride, ARGB8888 };
   struct gbm_bo *bo = gbm_bo_import(d, IMPORT_FD, &in, USE_RENDERING);
   if (!bo) { printf("child: import failed\n"); return 1; }
   uint32_t mstride;
   void *data = NULL;
   uint8_t *p = gbm_bo_map(bo, 0, 0, W, H, MAP_READ, &mstride, &data);
   if (!p) { printf("child: map failed\n"); return 1; }
   for (int y = 0; y < H; y++)
      for (int x = 0; x < W; x++) {
         uint32_t v;
         memcpy(&v, p + y * mstride + x * 4, 4);
         if (v != pattern(x, y)) { printf("child: pixel %d,%d is %08x, not %08x\n", x, y, v, pattern(x, y)); return 1; }
      }
   gbm_bo_unmap(bo, data);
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
      _exit(child(sv[1]));
   }
   close(sv[1]);
   struct gbm_device *d = device();
   if (!d) { printf("no device\n"); return 1; }
   struct gbm_bo *bo = gbm_bo_create(d, W, H, ARGB8888, USE_RENDERING | USE_LINEAR);
   if (!bo) { printf("gbm_bo_create failed\n"); return 1; }
   uint32_t mstride;
   void *data = NULL;
   uint8_t *p = gbm_bo_map(bo, 0, 0, W, H, MAP_WRITE, &mstride, &data);
   if (!p) { printf("map failed\n"); return 1; }
   for (int y = 0; y < H; y++)
      for (int x = 0; x < W; x++) {
         uint32_t v = pattern(x, y);
         memcpy(p + y * mstride + x * 4, &v, 4);
      }
   gbm_bo_unmap(bo, data);
   int fd = gbm_bo_get_fd(bo);
   uint32_t stride = gbm_bo_get_stride(bo);
   if (fd < 0) { printf("gbm_bo_get_fd failed\n"); return 1; }
   struct iovec iov = { &stride, sizeof stride };
   union { struct cmsghdr h; char buf[CMSG_SPACE(sizeof(int))]; } c;
   struct msghdr msg = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = c.buf, .msg_controllen = sizeof c.buf };
   struct cmsghdr *h = CMSG_FIRSTHDR(&msg);
   h->cmsg_level = SOL_SOCKET;
   h->cmsg_type = SCM_RIGHTS;
   h->cmsg_len = CMSG_LEN(sizeof(int));
   memcpy(CMSG_DATA(h), &fd, sizeof fd);
   if (sendmsg(sv[0], &msg, 0) != sizeof stride) { perror("sendmsg"); return 1; }
   int status;
   waitpid(pid, &status, 0);
   if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) { printf("child failed\n"); return 1; }
   printf("gbmshare ok: %dx%d, stride %u\n", W, H, stride);
   return 0;
}

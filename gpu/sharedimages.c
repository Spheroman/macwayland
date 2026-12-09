// VK_LAYER_MACWL_shared_images, a guest Vulkan layer (docs/gpu.md,
// "Shared images"): an optimal-tiling image made to share its memory (an
// opaque fd or a dma-buf) is made with DRM_FORMAT_MOD_LINEAR instead.
//
// Venus shares an image only with explicit DRM-format-modifier tiling (its
// renderer's memory is a dma-buf: "venus doesn't support legacy tiling"),
// so it turns away every optimal one; but Wine shares D3D11 and D3D12
// textures between devices as optimal images with opaque fds (DXVK and
// vkd3d-proton, over winevulkan's VK_KHR_external_memory_win32), as
// Unreal's video player does with each decoded frame, whose texture then
// stays empty. Optimal tiling's layout is the driver's own, and the GPU's
// one modifier is linear, so an optimal image may as well be a linear one:
// both ends of a share make theirs the same way, so they agree.
//
// The format query, image creation and the memory-requirements query from
// a create info are rewritten; VK_EXT_image_drm_format_modifier is enabled
// on every device that has it.
//
// And the timeline semaphores such a share is kept in step with (a D3D11
// keyed mutex's fence, a shared D3D12 fence), which Venus can't share at
// all (it exports sync files only; DXVK: "DxvkKeyedMutex: No fence
// provided", and Unreal crashed), are shared here, between the devices of
// this process: one exported as an opaque fd is a memfd standing for it,
// which a semaphore imports by joining it; each member stays a semaphore
// of its own device, and a value any one reaches (by the host or by a
// queue's submission, which a thread waits out) is signalled on the
// others. Another process's import fails, as it did.
//
// DISABLE_MACWL_SHARED_IMAGES=1 turns it off.
#define _GNU_SOURCE
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#include <vulkan/vk_layer.h>
#include <vulkan/vulkan.h>

#define EXPORT __attribute__((visibility("default")))

static const VkExternalMemoryHandleTypeFlags SHARED =
    VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT | VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
static const uint64_t LINEAR = 0;  // DRM_FORMAT_MOD_LINEAR

// One per instance and per device, found by the dispatch table pointer
// every handle starts with (an instance's physical devices share its).
struct instance {
    void *key;
    VkInstance handle;
    PFN_vkGetInstanceProcAddr gipa;
    PFN_vkDestroyInstance destroy;
    PFN_vkGetPhysicalDeviceImageFormatProperties2 format_props2;
    PFN_vkGetPhysicalDeviceExternalSemaphoreProperties semaphore_props;
    PFN_vkEnumerateDeviceExtensionProperties extensions;
    struct instance *next;
};
struct device {
    void *key;
    VkDevice handle;
    PFN_vkGetDeviceProcAddr gdpa;
    PFN_vkCreateSemaphore create_semaphore;
    PFN_vkDestroySemaphore destroy_semaphore;
    PFN_vkGetSemaphoreFdKHR get_semaphore_fd;
    PFN_vkImportSemaphoreFdKHR import_semaphore_fd;
    PFN_vkSignalSemaphore signal, signal_khr;
    PFN_vkGetSemaphoreCounterValue counter;
    PFN_vkQueueSubmit submit;
    PFN_vkQueueSubmit2 submit2, submit2_khr;
    PFN_vkDestroyDevice destroy;
    PFN_vkCreateImage create_image;
    PFN_vkGetDeviceImageMemoryRequirements image_reqs;
    PFN_vkGetDeviceImageMemoryRequirements image_reqs_khr;
    int modifiers;  // VK_EXT_image_drm_format_modifier is on
    struct device *next;
};
static struct instance *instances;
static struct device *devices;
static int lock;

static void take(void) {
    while (__atomic_exchange_n(&lock, 1, __ATOMIC_ACQUIRE))
        ;
}
static void give(void) { __atomic_store_n(&lock, 0, __ATOMIC_RELEASE); }
static void *key(const void *handle) { return *(void *const *)handle; }

static struct instance *instance_of(const void *handle) {
    take();
    struct instance *i = instances;
    while (i && i->key != key(handle))
        i = i->next;
    give();
    return i;
}
static struct device *device_of(const void *handle) {
    take();
    struct device *d = devices;
    while (d && d->key != key(handle))
        d = d->next;
    give();
    return d;
}

static const void *find(const void *chain, VkStructureType type) {
    for (const VkBaseInStructure *s = chain; s; s = s->pNext)
        if (s->sType == type)
            return s;
    return NULL;
}

// An optimal image that shares its memory, and nothing that already names
// a modifier.
static int shared_optimal(VkImageTiling tiling, const void *chain, VkStructureType ext_type) {
    if (tiling != VK_IMAGE_TILING_OPTIMAL)
        return 0;
    if (ext_type == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO) {
        const VkPhysicalDeviceExternalImageFormatInfo *e = find(chain, ext_type);
        return e && (e->handleType & SHARED);
    }
    const VkExternalMemoryImageCreateInfo *e = find(chain, ext_type);
    return e && (e->handleTypes & SHARED);
}

static VKAPI_ATTR VkResult VKAPI_CALL format_props2(VkPhysicalDevice pd, const VkPhysicalDeviceImageFormatInfo2 *info,
                                                    VkImageFormatProperties2 *props) {
    struct instance *i = instance_of(pd);
    if (!shared_optimal(info->tiling, info->pNext, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO))
        return i->format_props2(pd, info, props);
    VkPhysicalDeviceImageDrmFormatModifierInfoEXT mod = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT,
        .pNext = info->pNext,
        .drmFormatModifier = LINEAR,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
    };
    VkPhysicalDeviceImageFormatInfo2 linear = *info;
    linear.pNext = &mod;
    linear.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
    return i->format_props2(pd, &linear, props);
}

// The create info as the device gets it: linear in *out (with *mods
// chained), or the app's own.
static const VkImageCreateInfo *linear_info(struct device *d, const VkImageCreateInfo *info, VkImageCreateInfo *out,
                                            VkImageDrmFormatModifierListCreateInfoEXT *mods) {
    if (!d->modifiers || !shared_optimal(info->tiling, info->pNext, VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO))
        return info;
    *mods = (VkImageDrmFormatModifierListCreateInfoEXT){
        .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
        .pNext = info->pNext,
        .drmFormatModifierCount = 1,
        .pDrmFormatModifiers = &LINEAR,
    };
    *out = *info;
    out->pNext = mods;
    out->tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
    return out;
}

static VKAPI_ATTR VkResult VKAPI_CALL create_image(VkDevice dev, const VkImageCreateInfo *info,
                                                   const VkAllocationCallbacks *alloc, VkImage *image) {
    struct device *d = device_of(dev);
    VkImageCreateInfo linear;
    VkImageDrmFormatModifierListCreateInfoEXT mods;
    return d->create_image(dev, linear_info(d, info, &linear, &mods), alloc, image);
}

static void image_reqs_via(PFN_vkGetDeviceImageMemoryRequirements next, struct device *d, VkDevice dev,
                           const VkDeviceImageMemoryRequirements *info, VkMemoryRequirements2 *reqs) {
    VkImageCreateInfo linear;
    VkImageDrmFormatModifierListCreateInfoEXT mods;
    VkDeviceImageMemoryRequirements copy = *info;
    copy.pCreateInfo = linear_info(d, info->pCreateInfo, &linear, &mods);
    next(dev, &copy, reqs);
}
static VKAPI_ATTR void VKAPI_CALL image_reqs(VkDevice dev, const VkDeviceImageMemoryRequirements *info,
                                             VkMemoryRequirements2 *reqs) {
    struct device *d = device_of(dev);
    image_reqs_via(d->image_reqs, d, dev, info, reqs);
}
static VKAPI_ATTR void VKAPI_CALL image_reqs_khr(VkDevice dev, const VkDeviceImageMemoryRequirements *info,
                                                 VkMemoryRequirements2 *reqs) {
    struct device *d = device_of(dev);
    image_reqs_via(d->image_reqs_khr, d, dev, info, reqs);
}

// Shared timeline semaphores. Every timeline semaphore is known here (an
// import needs to know its target is one); one in a share has `shared`.
// All under `mu`, driver calls included (they're short, and so a
// semaphore can't be destroyed while the thread signals it).
struct shared {
    uint64_t latest;            // the highest value any member reached
    struct sem *members;
    dev_t dev[8];               // the memfds standing for it
    ino_t ino[8];
    int fds;
    struct shared *next;
};
struct sem {
    VkSemaphore handle;
    struct device *d;
    struct shared *shared;
    struct sem *next_member;
    struct sem *next;           // in its hash bucket
};
struct pending {
    VkSemaphore handle;
    uint64_t value;
};
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t work = PTHREAD_COND_INITIALIZER;
static struct sem *sems[1024];
static struct shared *shareds;
static int any_shared;          // read without `mu`, for the fast path
static struct pending *pendings;
static int npending, cap_pending;
static int thread_started;

static struct sem **bucket(VkSemaphore h) { return &sems[((uint64_t)h >> 4) % 1024]; }
static struct sem *sem_of(VkSemaphore h) {
    struct sem *s = *bucket(h);
    while (s && s->handle != h)
        s = s->next;
    return s;
}

static void leave_shared(struct sem *s) {
    if (!s->shared)
        return;
    for (struct sem **p = &s->shared->members; *p; p = &(*p)->next_member)
        if (*p == s) {
            *p = s->next_member;
            break;
        }
    s->shared = NULL;
}

static void join_shared(struct sem *s, struct shared *sh) {
    leave_shared(s);
    s->shared = sh;
    s->next_member = sh->members;
    sh->members = s;
}

static void signal_to(struct sem *s, uint64_t value) {
    uint64_t cur;
    if (!s->d->counter || s->d->counter(s->d->handle, s->handle, &cur) != VK_SUCCESS || cur >= value)
        return;
    VkSemaphoreSignalInfo info = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SIGNAL_INFO, .semaphore = s->handle, .value = value};
    (s->d->signal ? s->d->signal : s->d->signal_khr)(s->d->handle, &info);
}

// `from` reached `value`: so do the others.
static void propagate(struct sem *from, uint64_t value) {
    struct shared *sh = from->shared;
    if (value > sh->latest)
        sh->latest = value;
    for (struct sem *m = sh->members; m; m = m->next_member)
        if (m != from)
            signal_to(m, value);
}

// Waits out the values queues are to signal on members, polling each (a
// wait on one could hold up another that it waits for in turn).
static void *propagator(void *arg) {
    (void)arg;
    pthread_mutex_lock(&mu);
    for (;;) {
        while (!npending)
            pthread_cond_wait(&work, &mu);
        int progressed = 0;
        for (int i = 0; i < npending;) {
            struct sem *s = sem_of(pendings[i].handle);
            uint64_t cur = 0;
            int done = !s || !s->shared || !s->d->counter || s->d->counter(s->d->handle, s->handle, &cur) != VK_SUCCESS;
            if (!done && cur >= pendings[i].value) {
                propagate(s, cur);
                done = progressed = 1;
            }
            if (done)
                pendings[i] = pendings[--npending];
            else
                i++;
        }
        if (npending && !progressed) {
            pthread_mutex_unlock(&mu);
            usleep(200);
            pthread_mutex_lock(&mu);
        }
    }
    return NULL;
}

static void expect(VkSemaphore h, uint64_t value) {
    struct sem *s = sem_of(h);
    if (!s || !s->shared)
        return;
    if (npending == cap_pending) {
        cap_pending = cap_pending ? cap_pending * 2 : 64;
        pendings = realloc(pendings, cap_pending * sizeof *pendings);
    }
    pendings[npending++] = (struct pending){h, value};
    if (!thread_started) {
        pthread_t t;
        thread_started = !pthread_create(&t, NULL, propagator, NULL);
    }
    pthread_cond_signal(&work);
}

static int timeline(const void *chain) {
    const VkSemaphoreTypeCreateInfo *t = find(chain, VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO);
    return t && t->semaphoreType == VK_SEMAPHORE_TYPE_TIMELINE;
}

static VKAPI_ATTR void VKAPI_CALL semaphore_props(VkPhysicalDevice pd, const VkPhysicalDeviceExternalSemaphoreInfo *info,
                                                  VkExternalSemaphoreProperties *props) {
    if (info->handleType == VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT && timeline(info->pNext)) {
        props->exportFromImportedHandleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
        props->compatibleHandleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
        props->externalSemaphoreFeatures =
            VK_EXTERNAL_SEMAPHORE_FEATURE_EXPORTABLE_BIT | VK_EXTERNAL_SEMAPHORE_FEATURE_IMPORTABLE_BIT;
        return;
    }
    instance_of(pd)->semaphore_props(pd, info, props);
}

static VKAPI_ATTR VkResult VKAPI_CALL create_semaphore(VkDevice dev, const VkSemaphoreCreateInfo *info,
                                                       const VkAllocationCallbacks *alloc, VkSemaphore *out) {
    struct device *d = device_of(dev);
    if (!timeline(info->pNext))
        return d->create_semaphore(dev, info, alloc, out);
    // The driver isn't asked to export it (it can't); the export struct is
    // the app's, put back as it was.
    VkExportSemaphoreCreateInfo *exp = (VkExportSemaphoreCreateInfo *)find(info->pNext, VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO);
    VkExternalSemaphoreHandleTypeFlags types = exp ? exp->handleTypes : 0;
    if (exp)
        exp->handleTypes &= ~VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT;
    VkResult r = d->create_semaphore(dev, info, alloc, out);
    if (exp)
        exp->handleTypes = types;
    if (r != VK_SUCCESS)
        return r;
    struct sem *s = calloc(1, sizeof *s);
    s->handle = *out;
    s->d = d;
    pthread_mutex_lock(&mu);
    s->next = *bucket(*out);
    *bucket(*out) = s;
    if (types & VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT) {
        struct shared *sh = calloc(1, sizeof *sh);
        sh->next = shareds;
        shareds = sh;
        join_shared(s, sh);
        __atomic_store_n(&any_shared, 1, __ATOMIC_RELEASE);
    }
    pthread_mutex_unlock(&mu);
    return VK_SUCCESS;
}

static VKAPI_ATTR void VKAPI_CALL destroy_semaphore(VkDevice dev, VkSemaphore h, const VkAllocationCallbacks *alloc) {
    struct device *d = device_of(dev);
    pthread_mutex_lock(&mu);
    for (struct sem **p = bucket(h); *p; p = &(*p)->next)
        if ((*p)->handle == h) {
            struct sem *s = *p;
            *p = s->next;
            leave_shared(s);
            free(s);
            break;
        }
    // (Its handle may come back as another semaphore's.)
    for (int i = 0; i < npending;)
        if (pendings[i].handle == h)
            pendings[i] = pendings[--npending];
        else
            i++;
    pthread_mutex_unlock(&mu);
    d->destroy_semaphore(dev, h, alloc);
}

static VKAPI_ATTR VkResult VKAPI_CALL get_semaphore_fd(VkDevice dev, const VkSemaphoreGetFdInfoKHR *info, int *fd) {
    struct device *d = device_of(dev);
    if (info->handleType == VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT) {
        pthread_mutex_lock(&mu);
        struct sem *s = sem_of(info->semaphore);
        if (s && s->shared) {
            struct shared *sh = s->shared;
            struct stat st;
            int f = memfd_create("macwl-shared-semaphore", MFD_CLOEXEC);
            if (f < 0 || fstat(f, &st)) {
                if (f >= 0)
                    close(f);
                pthread_mutex_unlock(&mu);
                return VK_ERROR_TOO_MANY_OBJECTS;
            }
            int k = sh->fds < 8 ? sh->fds++ : 7;
            sh->dev[k] = st.st_dev;
            sh->ino[k] = st.st_ino;
            pthread_mutex_unlock(&mu);
            *fd = f;
            return VK_SUCCESS;
        }
        pthread_mutex_unlock(&mu);
    }
    return d->get_semaphore_fd(dev, info, fd);
}

static VKAPI_ATTR VkResult VKAPI_CALL import_semaphore_fd(VkDevice dev, const VkImportSemaphoreFdInfoKHR *info) {
    struct device *d = device_of(dev);
    struct stat st;
    if (info->handleType == VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT && !fstat(info->fd, &st)) {
        pthread_mutex_lock(&mu);
        struct shared *sh = shareds;
        for (; sh; sh = sh->next) {
            int k = 0;
            while (k < sh->fds && !(sh->dev[k] == st.st_dev && sh->ino[k] == st.st_ino))
                k++;
            if (k < sh->fds)
                break;
        }
        struct sem *s = sem_of(info->semaphore);
        if (sh && s) {
            join_shared(s, sh);
            signal_to(s, sh->latest);
            pthread_mutex_unlock(&mu);
            close(info->fd);  // an import takes the fd
            return VK_SUCCESS;
        }
        pthread_mutex_unlock(&mu);
        if (sh)
            return VK_ERROR_INVALID_EXTERNAL_HANDLE;  // not a timeline semaphore
    }
    return d->import_semaphore_fd(dev, info);
}

static void signalled(VkSemaphore h, uint64_t value, int host) {
    pthread_mutex_lock(&mu);
    struct sem *s = sem_of(h);
    if (s && s->shared) {
        if (host)
            propagate(s, value);
        else
            expect(h, value);
    }
    pthread_mutex_unlock(&mu);
}

static VkResult signal_via(PFN_vkSignalSemaphore next, VkDevice dev, const VkSemaphoreSignalInfo *info) {
    VkResult r = next(dev, info);
    if (r == VK_SUCCESS && __atomic_load_n(&any_shared, __ATOMIC_ACQUIRE))
        signalled(info->semaphore, info->value, 1);
    return r;
}
static VKAPI_ATTR VkResult VKAPI_CALL signal_semaphore(VkDevice dev, const VkSemaphoreSignalInfo *info) {
    return signal_via(device_of(dev)->signal, dev, info);
}
static VKAPI_ATTR VkResult VKAPI_CALL signal_semaphore_khr(VkDevice dev, const VkSemaphoreSignalInfo *info) {
    return signal_via(device_of(dev)->signal_khr, dev, info);
}

static VKAPI_ATTR VkResult VKAPI_CALL queue_submit(VkQueue q, uint32_t n, const VkSubmitInfo *submits, VkFence fence) {
    VkResult r = device_of(q)->submit(q, n, submits, fence);
    if (r != VK_SUCCESS || !__atomic_load_n(&any_shared, __ATOMIC_ACQUIRE))
        return r;
    for (uint32_t i = 0; i < n; i++) {
        const VkTimelineSemaphoreSubmitInfo *t = find(submits[i].pNext, VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO);
        for (uint32_t j = 0; t && j < submits[i].signalSemaphoreCount && j < t->signalSemaphoreValueCount; j++)
            signalled(submits[i].pSignalSemaphores[j], t->pSignalSemaphoreValues[j], 0);
    }
    return r;
}

static VkResult submit2_via(PFN_vkQueueSubmit2 next, VkQueue q, uint32_t n, const VkSubmitInfo2 *submits, VkFence fence) {
    VkResult r = next(q, n, submits, fence);
    if (r != VK_SUCCESS || !__atomic_load_n(&any_shared, __ATOMIC_ACQUIRE))
        return r;
    for (uint32_t i = 0; i < n; i++)
        for (uint32_t j = 0; j < submits[i].signalSemaphoreInfoCount; j++)
            signalled(submits[i].pSignalSemaphoreInfos[j].semaphore, submits[i].pSignalSemaphoreInfos[j].value, 0);
    return r;
}
static VKAPI_ATTR VkResult VKAPI_CALL queue_submit2(VkQueue q, uint32_t n, const VkSubmitInfo2 *s, VkFence f) {
    return submit2_via(device_of(q)->submit2, q, n, s, f);
}
static VKAPI_ATTR VkResult VKAPI_CALL queue_submit2_khr(VkQueue q, uint32_t n, const VkSubmitInfo2 *s, VkFence f) {
    return submit2_via(device_of(q)->submit2_khr, q, n, s, f);
}

static VKAPI_ATTR VkResult VKAPI_CALL create_instance(const VkInstanceCreateInfo *info, const VkAllocationCallbacks *alloc,
                                                      VkInstance *inst) {
    VkLayerInstanceCreateInfo *link = (VkLayerInstanceCreateInfo *)info->pNext;
    while (link && !(link->sType == VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO && link->function == VK_LAYER_LINK_INFO))
        link = (VkLayerInstanceCreateInfo *)link->pNext;
    if (!link)
        return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr gipa = link->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    link->u.pLayerInfo = link->u.pLayerInfo->pNext;
    PFN_vkCreateInstance next = (PFN_vkCreateInstance)gipa(NULL, "vkCreateInstance");
    VkResult r = next(info, alloc, inst);
    if (r != VK_SUCCESS)
        return r;
    struct instance *i = calloc(1, sizeof *i);
    i->key = key(*inst);
    i->handle = *inst;
    i->gipa = gipa;
    i->destroy = (PFN_vkDestroyInstance)gipa(*inst, "vkDestroyInstance");
    i->format_props2 = (PFN_vkGetPhysicalDeviceImageFormatProperties2)gipa(*inst, "vkGetPhysicalDeviceImageFormatProperties2");
    if (!i->format_props2)
        i->format_props2 = (PFN_vkGetPhysicalDeviceImageFormatProperties2)gipa(*inst, "vkGetPhysicalDeviceImageFormatProperties2KHR");
    i->extensions = (PFN_vkEnumerateDeviceExtensionProperties)gipa(*inst, "vkEnumerateDeviceExtensionProperties");
    i->semaphore_props = (PFN_vkGetPhysicalDeviceExternalSemaphoreProperties)gipa(*inst, "vkGetPhysicalDeviceExternalSemaphoreProperties");
    if (!i->semaphore_props)
        i->semaphore_props = (PFN_vkGetPhysicalDeviceExternalSemaphoreProperties)gipa(*inst, "vkGetPhysicalDeviceExternalSemaphorePropertiesKHR");
    take();
    i->next = instances;
    instances = i;
    give();
    return VK_SUCCESS;
}

static VKAPI_ATTR void VKAPI_CALL destroy_instance(VkInstance inst, const VkAllocationCallbacks *alloc) {
    struct instance *i = instance_of(inst);
    PFN_vkDestroyInstance next = i->destroy;
    take();
    for (struct instance **p = &instances; *p; p = &(*p)->next)
        if (*p == i) {
            *p = i->next;
            break;
        }
    give();
    free(i);
    next(inst, alloc);
}

static int has_extension(struct instance *i, VkPhysicalDevice pd, const char *name) {
    uint32_t n = 0;
    if (i->extensions(pd, NULL, &n, NULL) != VK_SUCCESS || !n)
        return 0;
    VkExtensionProperties *props = calloc(n, sizeof *props);
    int found = 0;
    if (i->extensions(pd, NULL, &n, props) == VK_SUCCESS)
        for (uint32_t k = 0; k < n && !found; k++)
            found = !strcmp(props[k].extensionName, name);
    free(props);
    return found;
}

static VKAPI_ATTR VkResult VKAPI_CALL create_device(VkPhysicalDevice pd, const VkDeviceCreateInfo *info,
                                                    const VkAllocationCallbacks *alloc, VkDevice *dev) {
    VkLayerDeviceCreateInfo *link = (VkLayerDeviceCreateInfo *)info->pNext;
    while (link && !(link->sType == VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO && link->function == VK_LAYER_LINK_INFO))
        link = (VkLayerDeviceCreateInfo *)link->pNext;
    if (!link)
        return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr gipa = link->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    PFN_vkGetDeviceProcAddr gdpa = link->u.pLayerInfo->pfnNextGetDeviceProcAddr;
    link->u.pLayerInfo = link->u.pLayerInfo->pNext;
    struct instance *i = instance_of(pd);
    PFN_vkCreateDevice next = (PFN_vkCreateDevice)gipa(i->handle, "vkCreateDevice");

    // VK_EXT_image_drm_format_modifier, if the app didn't ask for it.
    const char *mod_ext = VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME;
    int asked = 0;
    for (uint32_t k = 0; k < info->enabledExtensionCount; k++)
        asked |= !strcmp(info->ppEnabledExtensionNames[k], mod_ext);
    int modifiers = asked || has_extension(i, pd, mod_ext);
    VkDeviceCreateInfo with = *info;
    const char **names = NULL;
    if (modifiers && !asked) {
        names = calloc(info->enabledExtensionCount + 1, sizeof *names);
        memcpy(names, info->ppEnabledExtensionNames, info->enabledExtensionCount * sizeof *names);
        names[info->enabledExtensionCount] = mod_ext;
        with.enabledExtensionCount++;
        with.ppEnabledExtensionNames = names;
    }
    VkResult r = next(pd, &with, alloc, dev);
    free(names);
    if (r != VK_SUCCESS)
        return r;
    struct device *d = calloc(1, sizeof *d);
    d->key = key(*dev);
    d->handle = *dev;
    d->gdpa = gdpa;
#define G(field, type, name) d->field = (type)gdpa(*dev, name);
    G(create_semaphore, PFN_vkCreateSemaphore, "vkCreateSemaphore")
    G(destroy_semaphore, PFN_vkDestroySemaphore, "vkDestroySemaphore")
    G(get_semaphore_fd, PFN_vkGetSemaphoreFdKHR, "vkGetSemaphoreFdKHR")
    G(import_semaphore_fd, PFN_vkImportSemaphoreFdKHR, "vkImportSemaphoreFdKHR")
    G(signal, PFN_vkSignalSemaphore, "vkSignalSemaphore")
    G(signal_khr, PFN_vkSignalSemaphore, "vkSignalSemaphoreKHR")
    G(counter, PFN_vkGetSemaphoreCounterValue, "vkGetSemaphoreCounterValue")
    G(submit, PFN_vkQueueSubmit, "vkQueueSubmit")
    G(submit2, PFN_vkQueueSubmit2, "vkQueueSubmit2")
    G(submit2_khr, PFN_vkQueueSubmit2, "vkQueueSubmit2KHR")
#undef G
    if (!d->counter)
        d->counter = (PFN_vkGetSemaphoreCounterValue)gdpa(*dev, "vkGetSemaphoreCounterValueKHR");
    d->modifiers = modifiers;
    d->destroy = (PFN_vkDestroyDevice)gdpa(*dev, "vkDestroyDevice");
    d->create_image = (PFN_vkCreateImage)gdpa(*dev, "vkCreateImage");
    d->image_reqs = (PFN_vkGetDeviceImageMemoryRequirements)gdpa(*dev, "vkGetDeviceImageMemoryRequirements");
    d->image_reqs_khr = (PFN_vkGetDeviceImageMemoryRequirements)gdpa(*dev, "vkGetDeviceImageMemoryRequirementsKHR");
    take();
    d->next = devices;
    devices = d;
    give();
    return VK_SUCCESS;
}

static VKAPI_ATTR void VKAPI_CALL destroy_device(VkDevice dev, const VkAllocationCallbacks *alloc) {
    struct device *d = device_of(dev);
    PFN_vkDestroyDevice next = d->destroy;
    take();
    for (struct device **p = &devices; *p; p = &(*p)->next)
        if (*p == d) {
            *p = d->next;
            break;
        }
    give();
    free(d);
    next(dev, alloc);
}

EXPORT VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL macwl_shared_images_GetDeviceProcAddr(VkDevice dev, const char *name);

static PFN_vkVoidFunction device_function(const char *name) {
#define F(n, f) \
    if (!strcmp(name, n)) return (PFN_vkVoidFunction)f;
    F("vkGetDeviceProcAddr", macwl_shared_images_GetDeviceProcAddr)
    F("vkCreateImage", create_image)
    F("vkDestroyDevice", destroy_device)
    F("vkGetDeviceImageMemoryRequirements", image_reqs)
    F("vkGetDeviceImageMemoryRequirementsKHR", image_reqs_khr)
    F("vkCreateSemaphore", create_semaphore)
    F("vkDestroySemaphore", destroy_semaphore)
    F("vkGetSemaphoreFdKHR", get_semaphore_fd)
    F("vkImportSemaphoreFdKHR", import_semaphore_fd)
    F("vkSignalSemaphore", signal_semaphore)
    F("vkSignalSemaphoreKHR", signal_semaphore_khr)
    F("vkQueueSubmit", queue_submit)
    F("vkQueueSubmit2", queue_submit2)
    F("vkQueueSubmit2KHR", queue_submit2_khr)
#undef F
    return NULL;
}

EXPORT VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL macwl_shared_images_GetDeviceProcAddr(VkDevice dev, const char *name) {
    struct device *d = device_of(dev);
    PFN_vkVoidFunction own = device_function(name);
    PFN_vkVoidFunction next = d->gdpa(dev, name);
    // Only what the device has (vkGetDeviceImageMemoryRequirementsKHR
    // without maintenance4 is NULL, and stays so).
    return own && next ? own : next;
}

EXPORT VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL macwl_shared_images_GetInstanceProcAddr(VkInstance inst, const char *name) {
#define F(n, f) \
    if (!strcmp(name, n)) return (PFN_vkVoidFunction)f;
    F("vkGetInstanceProcAddr", macwl_shared_images_GetInstanceProcAddr)
    F("vkCreateInstance", create_instance)
    F("vkDestroyInstance", destroy_instance)
    F("vkCreateDevice", create_device)
    F("vkGetPhysicalDeviceImageFormatProperties2", format_props2)
    F("vkGetPhysicalDeviceImageFormatProperties2KHR", format_props2)
    F("vkGetPhysicalDeviceExternalSemaphoreProperties", semaphore_props)
    F("vkGetPhysicalDeviceExternalSemaphorePropertiesKHR", semaphore_props)
#undef F
    if (!inst)
        return NULL;
    struct instance *i = instance_of(inst);
    PFN_vkVoidFunction own = device_function(name);
    PFN_vkVoidFunction next = i->gipa(inst, name);
    return own && next ? own : next;
}

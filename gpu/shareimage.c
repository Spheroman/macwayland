// An image shared between two Vulkan devices of one process, as Wine
// shares a D3D11 texture (DXVK) with D3D12 (vkd3d-proton): the memory
// exported as an opaque fd by one device and imported by the other.
// Unreal's video player decodes into a shared D3D11 texture that D3D12
// reads (docs/steam.md, "Videos").
//
// Lists which formats the GPU can export so (DXVK's sharing check), then
// for each, makes an optimal-tiling image on device A, clears it to a
// colour, and reads it back on device B through the imported memory.
// Then shares a timeline semaphore the same way (share_semaphore). Prints
// "shareimage ok" if every exportable format read back right, RGBA8 was
// exportable both ways, and the semaphore's values crossed.
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <vulkan/vulkan.h>

#define CHECK(x)                                          \
    do {                                                  \
        VkResult r_ = (x);                                \
        if (r_ != VK_SUCCESS) {                           \
            printf("%s failed: %d\n", #x, r_);            \
            return -1;                                    \
        }                                                 \
    } while (0)

static VkPhysicalDevice pd;
static int modifier;  // ask for DRM_FORMAT_MOD_LINEAR, as Venus wants of a shared image
static const uint64_t linear_mod = 0;
static const VkExternalMemoryHandleTypeFlagBits FD = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;

struct dev {
    VkDevice d;
    VkQueue q;
    VkCommandPool pool;
    PFN_vkGetMemoryFdKHR get_fd;
};

static int make_device(struct dev *v) {
    float prio = 1;
    VkDeviceQueueCreateInfo qi = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueCount = 1, .pQueuePriorities = &prio};
    const char *exts[] = {"VK_KHR_external_memory_fd", "VK_EXT_image_drm_format_modifier", "VK_KHR_external_semaphore_fd"};
    VkPhysicalDeviceVulkan12Features f12 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES, .timelineSemaphore = VK_TRUE};
    VkDeviceCreateInfo di = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .pNext = &f12, .queueCreateInfoCount = 1, .pQueueCreateInfos = &qi,
                             .enabledExtensionCount = 3, .ppEnabledExtensionNames = exts};
    CHECK(vkCreateDevice(pd, &di, NULL, &v->d));
    vkGetDeviceQueue(v->d, 0, 0, &v->q);
    VkCommandPoolCreateInfo pi = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT};
    CHECK(vkCreateCommandPool(v->d, &pi, NULL, &v->pool));
    v->get_fd = (PFN_vkGetMemoryFdKHR)vkGetDeviceProcAddr(v->d, "vkGetMemoryFdKHR");
    return 0;
}

static uint32_t memory_type(uint32_t bits, VkMemoryPropertyFlags want) {
    VkPhysicalDeviceMemoryProperties mp;
    vkGetPhysicalDeviceMemoryProperties(pd, &mp);
    for (uint32_t i = 0; i < mp.memoryTypeCount; i++)
        if ((bits & (1u << i)) && (mp.memoryTypes[i].propertyFlags & want) == want)
            return i;
    return UINT32_MAX;
}

static VkImage make_image(struct dev *v, VkFormat f) {
    VkImageDrmFormatModifierListCreateInfoEXT mods = {.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
                                                      .drmFormatModifierCount = 1, .pDrmFormatModifiers = &linear_mod};
    VkExternalMemoryImageCreateInfo ext = {.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO, .pNext = modifier ? &mods : NULL, .handleTypes = FD};
    VkImageCreateInfo ii = {.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, .pNext = &ext, .imageType = VK_IMAGE_TYPE_2D, .format = f,
                            .extent = {64, 64, 1}, .mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT,
                            .tiling = modifier ? VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT : VK_IMAGE_TILING_OPTIMAL,
                            .usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT};
    VkImage img = VK_NULL_HANDLE;
    if (vkCreateImage(v->d, &ii, NULL, &img) != VK_SUCCESS)
        return VK_NULL_HANDLE;
    return img;
}

static VkCommandBuffer begin(struct dev *v) {
    VkCommandBufferAllocateInfo ai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = v->pool,
                                      .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1};
    VkCommandBuffer cb;
    vkAllocateCommandBuffers(v->d, &ai, &cb);
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    vkBeginCommandBuffer(cb, &bi);
    return cb;
}

static int submit(struct dev *v, VkCommandBuffer cb) {
    vkEndCommandBuffer(cb);
    VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb};
    CHECK(vkQueueSubmit(v->q, 1, &si, VK_NULL_HANDLE));
    CHECK(vkQueueWaitIdle(v->q));
    return 0;
}

static void barrier(VkCommandBuffer cb, VkImage img, VkImageLayout from, VkImageLayout to) {
    VkImageMemoryBarrier b = {.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER, .srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
                              .dstAccessMask = VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT, .oldLayout = from, .newLayout = to,
                              .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .image = img,
                              .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
    vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 0, NULL, 0, NULL, 1, &b);
}

// Clear on A, read the first texel's first byte on B. 1 if it matched, 0 if
// not, -1 on failure.
static int share(struct dev *a, struct dev *b, VkFormat f) {
    VkImage ia = make_image(a, f), ib = make_image(b, f);
    if (!ia || !ib) {
        printf("  %d: vkCreateImage failed\n", f);
        return -1;
    }
    VkMemoryRequirements req;
    vkGetImageMemoryRequirements(a->d, ia, &req);
    VkMemoryDedicatedAllocateInfo ded = {.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, .image = ia};
    VkExportMemoryAllocateInfo exp = {.sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO, .pNext = &ded, .handleTypes = FD};
    VkMemoryAllocateInfo mi = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .pNext = &exp, .allocationSize = req.size,
                               .memoryTypeIndex = memory_type(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)};
    VkDeviceMemory ma, mb;
    CHECK(vkAllocateMemory(a->d, &mi, NULL, &ma));
    CHECK(vkBindImageMemory(a->d, ia, ma, 0));
    VkMemoryGetFdInfoKHR gi = {.sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR, .memory = ma, .handleType = FD};
    int fd = -1;
    CHECK(a->get_fd(a->d, &gi, &fd));

    VkMemoryRequirements reqb;
    vkGetImageMemoryRequirements(b->d, ib, &reqb);
    VkMemoryDedicatedAllocateInfo dedb = {.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, .image = ib};
    VkImportMemoryFdInfoKHR imp = {.sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR, .pNext = &dedb, .handleType = FD, .fd = fd};
    VkMemoryAllocateInfo mib = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .pNext = &imp, .allocationSize = req.size,
                                .memoryTypeIndex = memory_type(reqb.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)};
    CHECK(vkAllocateMemory(b->d, &mib, NULL, &mb));
    CHECK(vkBindImageMemory(b->d, ib, mb, 0));

    VkCommandBuffer cb = begin(a);
    barrier(cb, ia, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
    VkClearColorValue c = {.float32 = {0.5f, 0.25f, 0.75f, 1.0f}};
    VkImageSubresourceRange r = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    vkCmdClearColorImage(cb, ia, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, &c, 1, &r);
    barrier(cb, ia, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_GENERAL);
    if (submit(a, cb))
        return -1;

    VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = 64 * 64 * 16, .usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT};
    VkBuffer buf;
    CHECK(vkCreateBuffer(b->d, &bi, NULL, &buf));
    VkMemoryRequirements breq;
    vkGetBufferMemoryRequirements(b->d, buf, &breq);
    VkMemoryAllocateInfo bmi = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = breq.size,
                                .memoryTypeIndex = memory_type(breq.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)};
    VkDeviceMemory bm;
    CHECK(vkAllocateMemory(b->d, &bmi, NULL, &bm));
    CHECK(vkBindBufferMemory(b->d, buf, bm, 0));
    cb = begin(b);
    barrier(cb, ib, VK_IMAGE_LAYOUT_GENERAL, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL);
    VkBufferImageCopy copy = {.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}, .imageExtent = {64, 64, 1}};
    vkCmdCopyImageToBuffer(cb, ib, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, buf, 1, &copy);
    if (submit(b, cb))
        return -1;
    uint8_t *p;
    CHECK(vkMapMemory(b->d, bm, 0, VK_WHOLE_SIZE, 0, (void **)&p));
    // The middle texel's first channel: R (or B for BGRA) of the clear
    // colour, 0.5 (a half float's 0x3800) or 0.75.
    int half = f == VK_FORMAT_R16G16B16A16_SFLOAT;
    int texel = 32 * 64 + 32;
    unsigned got = half ? ((uint16_t *)p)[texel * 4]
                        : p[texel * (f == VK_FORMAT_R8_UNORM ? 1 : f == VK_FORMAT_R8G8_UNORM ? 2 : 4)];
    unsigned want = half ? 0x3800 : f == VK_FORMAT_B8G8R8A8_UNORM ? 191 : 128;
    printf("  format %d: B read %#x, A wrote %#x\n", f, got, want);
    vkUnmapMemory(b->d, bm);
    return got + 1 >= want && got <= want + 1;
}

// A timeline semaphore of A's, exported as an opaque fd, imported by one of
// B's (a keyed mutex's fence): a value signalled on either, by the host or
// by a queue, reaches the other. 1 if it did.
static int share_semaphore(struct dev *a, struct dev *b) {
    VkExternalSemaphoreProperties ep = {.sType = VK_STRUCTURE_TYPE_EXTERNAL_SEMAPHORE_PROPERTIES};
    VkSemaphoreTypeCreateInfo type = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO, .semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE};
    VkPhysicalDeviceExternalSemaphoreInfo si = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_SEMAPHORE_INFO, .pNext = &type,
                                                .handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT};
    vkGetPhysicalDeviceExternalSemaphoreProperties(pd, &si, &ep);
    printf("timeline semaphore opaque fd: features %#x\n", ep.externalSemaphoreFeatures);
    if (!(ep.externalSemaphoreFeatures & VK_EXTERNAL_SEMAPHORE_FEATURE_EXPORTABLE_BIT))
        return 0;
    VkExportSemaphoreCreateInfo exp = {.sType = VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO,
                                       .handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT};
    type.pNext = &exp;
    VkSemaphoreCreateInfo ci = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO, .pNext = &type};
    VkSemaphore sa, sb;
    CHECK(vkCreateSemaphore(a->d, &ci, NULL, &sa));
    type.pNext = NULL;
    CHECK(vkCreateSemaphore(b->d, &ci, NULL, &sb));
    int fd = -1;
    VkSemaphoreGetFdInfoKHR gi = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR, .semaphore = sa,
                                  .handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT};
    CHECK(((PFN_vkGetSemaphoreFdKHR)vkGetDeviceProcAddr(a->d, "vkGetSemaphoreFdKHR"))(a->d, &gi, &fd));
    VkImportSemaphoreFdInfoKHR ii = {.sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR, .semaphore = sb,
                                     .handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT, .fd = fd};
    CHECK(((PFN_vkImportSemaphoreFdKHR)vkGetDeviceProcAddr(b->d, "vkImportSemaphoreFdKHR"))(b->d, &ii));

    VkSemaphoreSignalInfo sig = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_SIGNAL_INFO, .semaphore = sa, .value = 3};
    CHECK(vkSignalSemaphore(a->d, &sig));
    uint64_t v3 = 3, v5 = 5;
    VkSemaphoreWaitInfo wb = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO, .semaphoreCount = 1, .pSemaphores = &sb, .pValues = &v3};
    VkResult host = vkWaitSemaphores(b->d, &wb, 1000000000ull);

    // B's queue signals 5 once it has waited for 3.
    VkTimelineSemaphoreSubmitInfo tl = {.sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO, .waitSemaphoreValueCount = 1,
                                        .pWaitSemaphoreValues = &v3, .signalSemaphoreValueCount = 1, .pSignalSemaphoreValues = &v5};
    VkPipelineStageFlags stage = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
    VkSubmitInfo sub = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .pNext = &tl, .waitSemaphoreCount = 1, .pWaitSemaphores = &sb,
                        .pWaitDstStageMask = &stage, .signalSemaphoreCount = 1, .pSignalSemaphores = &sb};
    CHECK(vkQueueSubmit(b->q, 1, &sub, VK_NULL_HANDLE));
    VkSemaphoreWaitInfo wa = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO, .semaphoreCount = 1, .pSemaphores = &sa, .pValues = &v5};
    VkResult queue = vkWaitSemaphores(a->d, &wa, 1000000000ull);
    printf("  host signal reached B: %d, B's queue signal reached A: %d\n", host, queue);
    vkQueueWaitIdle(b->q);
    vkDestroySemaphore(a->d, sa, NULL);
    vkDestroySemaphore(b->d, sb, NULL);
    return host == VK_SUCCESS && queue == VK_SUCCESS;
}

int main(void) {
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_3};
    VkInstanceCreateInfo ici = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
    VkInstance inst;
    if (vkCreateInstance(&ici, NULL, &inst) != VK_SUCCESS) {
        printf("no instance\n");
        return 1;
    }
    uint32_t n = 1;
    vkEnumeratePhysicalDevices(inst, &n, &pd);
    if (!n) {
        printf("no device\n");
        return 1;
    }
    const VkFormat formats[] = {VK_FORMAT_R8G8B8A8_UNORM, VK_FORMAT_B8G8R8A8_UNORM, VK_FORMAT_R8_UNORM, VK_FORMAT_R8G8_UNORM,
                                VK_FORMAT_R16G16B16A16_SFLOAT, VK_FORMAT_G8_B8R8_2PLANE_420_UNORM};
    struct dev a, b;
    if (make_device(&a) || make_device(&b))
        return 1;
    int ok = 1;
    for (modifier = 0; modifier < 2; modifier++) {
    printf("%s tiling:\n", modifier ? "linear-modifier" : "optimal");
    int exportable[6] = {0};
    for (int i = 0; i < 6; i++) {
        VkPhysicalDeviceImageDrmFormatModifierInfoEXT mi = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT,
                                                            .drmFormatModifier = 0, .sharingMode = VK_SHARING_MODE_EXCLUSIVE};
        VkPhysicalDeviceExternalImageFormatInfo ei = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO, .pNext = modifier ? &mi : NULL, .handleType = FD};
        VkPhysicalDeviceImageFormatInfo2 fi = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2, .pNext = &ei, .format = formats[i],
                                               .type = VK_IMAGE_TYPE_2D, .tiling = modifier ? VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT : VK_IMAGE_TILING_OPTIMAL,
                                               .usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT};
        VkExternalImageFormatProperties ep = {.sType = VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES};
        VkImageFormatProperties2 fp = {.sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2, .pNext = &ep};
        VkResult r = vkGetPhysicalDeviceImageFormatProperties2(pd, &fi, &fp);
        VkExternalMemoryFeatureFlags feat = ep.externalMemoryProperties.externalMemoryFeatures;
        exportable[i] = r == VK_SUCCESS && (feat & VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT) && (feat & VK_EXTERNAL_MEMORY_FEATURE_IMPORTABLE_BIT);
        printf("format %d: result %d, features %#x, compatible %#x\n", formats[i], r, feat, ep.externalMemoryProperties.compatibleHandleTypes);
    }
    ok &= exportable[0];  // RGBA8 at least, as DXVK needs
    for (int i = 0; i < 5; i++) {  // NV12 aside: the clear can't do planes
        if (!exportable[i])
            continue;
        int s = share(&a, &b, formats[i]);
        ok &= s == 1;
    }
    }
    ok &= share_semaphore(&a, &b) == 1;
    printf(ok ? "shareimage ok\n" : "shareimage FAILED\n");
    return !ok;
}

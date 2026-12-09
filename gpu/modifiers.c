// VK_EXT_image_drm_format_modifier as the GPU offers it (docs/gpu.md,
// "DRM format modifiers"): one modifier, DRM_FORMAT_MOD_LINEAR, a linear
// image. Zink exports an image it didn't make shareable (Xwayland's glamor
// pixmaps, for DRI3) only through it.
//
// Queries B8G8R8A8_UNORM's modifiers with the two modifier lists chained
// apart (the reply's chain comes back in the order the guest sent it, or
// Venus's decoder faults), asks about an image with the linear modifier,
// makes one from a modifier list, and reads back its modifier and its
// memory plane's layout. Prints "modifiers ok" and what it found.
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <vulkan/vulkan.h>

#define CHECK(x)                                          \
    do {                                                  \
        VkResult r_ = (x);                                \
        if (r_ != VK_SUCCESS) {                           \
            printf("%s failed: %d\n", #x, r_);            \
            return 1;                                     \
        }                                                 \
    } while (0)

int main(void) {
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_3};
    VkInstanceCreateInfo ici = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
    VkInstance inst;
    CHECK(vkCreateInstance(&ici, NULL, &inst));
    VkPhysicalDevice pds[4];
    uint32_t n = 4;
    vkEnumeratePhysicalDevices(inst, &n, pds);
    if (!n) {
        printf("no device\n");
        return 1;
    }
    VkPhysicalDevice pd = pds[0];

    VkDrmFormatModifierPropertiesEXT mods[4] = {0};
    VkDrmFormatModifierProperties2EXT mods2[4] = {0};
    VkDrmFormatModifierPropertiesList2EXT list2 = {
        .sType = VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_2_EXT,
        .drmFormatModifierCount = 4,
        .pDrmFormatModifierProperties = mods2,
    };
    VkFormatProperties3 props3 = {.sType = VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_3, .pNext = &list2};
    VkDrmFormatModifierPropertiesListEXT list = {
        .sType = VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT,
        .pNext = &props3,
        .drmFormatModifierCount = 4,
        .pDrmFormatModifierProperties = mods,
    };
    VkFormatProperties2 props = {.sType = VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2, .pNext = &list};
    vkGetPhysicalDeviceFormatProperties2(pd, VK_FORMAT_B8G8R8A8_UNORM, &props);

    float prio = 1;
    VkDeviceQueueCreateInfo qci = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueCount = 1, .pQueuePriorities = &prio};
    const char *exts[] = {VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME};
    VkDeviceCreateInfo dci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &qci,
        .enabledExtensionCount = 1,
        .ppEnabledExtensionNames = exts,
    };
    VkDevice dev;
    CHECK(vkCreateDevice(pd, &dci, NULL, &dev));

    const VkImageUsageFlags usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
    VkPhysicalDeviceImageDrmFormatModifierInfoEXT minfo = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT,
        .drmFormatModifier = 0,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
    };
    VkPhysicalDeviceImageFormatInfo2 ifi = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2,
        .pNext = &minfo,
        .format = VK_FORMAT_B8G8R8A8_UNORM,
        .type = VK_IMAGE_TYPE_2D,
        .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
        .usage = usage,
    };
    VkImageFormatProperties2 ifp = {.sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2};
    CHECK(vkGetPhysicalDeviceImageFormatProperties2(pd, &ifi, &ifp));

    const uint64_t linear = 0;
    VkImageDrmFormatModifierListCreateInfoEXT mlist = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
        .drmFormatModifierCount = 1,
        .pDrmFormatModifiers = &linear,
    };
    VkImageCreateInfo ci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &mlist,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = VK_FORMAT_B8G8R8A8_UNORM,
        .extent = {256, 128, 1},
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
        .usage = usage,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    VkImage img;
    CHECK(vkCreateImage(dev, &ci, NULL, &img));
    PFN_vkGetImageDrmFormatModifierPropertiesEXT get_modifier =
        (PFN_vkGetImageDrmFormatModifierPropertiesEXT)vkGetDeviceProcAddr(dev, "vkGetImageDrmFormatModifierPropertiesEXT");
    VkImageDrmFormatModifierPropertiesEXT mprops = {.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_PROPERTIES_EXT, .drmFormatModifier = 1234};
    CHECK(get_modifier(dev, img, &mprops));
    VkImageSubresource sub = {.aspectMask = VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT};
    VkSubresourceLayout layout = {0};
    vkGetImageSubresourceLayout(dev, img, &sub, &layout);

    int ok = list.drmFormatModifierCount == 1 && mods[0].drmFormatModifier == 0 && mods[0].drmFormatModifierPlaneCount == 1 &&
             mods[0].drmFormatModifierTilingFeatures != 0 && list2.drmFormatModifierCount == 1 && mods2[0].drmFormatModifier == 0 &&
             mprops.drmFormatModifier == 0 && layout.rowPitch >= 256 * 4;
    printf("%s: format %u modifier(s), %#llx with %u plane(s); list2 %u, %#llx; image modifier %#llx, row pitch %llu\n",
           ok ? "modifiers ok" : "modifiers WRONG", list.drmFormatModifierCount, (unsigned long long)mods[0].drmFormatModifier,
           mods[0].drmFormatModifierPlaneCount, list2.drmFormatModifierCount, (unsigned long long)mods2[0].drmFormatModifier,
           (unsigned long long)mprops.drmFormatModifier, (unsigned long long)layout.rowPitch);
    vkDestroyImage(dev, img, NULL);
    vkDestroyDevice(dev, NULL);
    vkDestroyInstance(inst, NULL);
    return ok ? 0 : 1;
}

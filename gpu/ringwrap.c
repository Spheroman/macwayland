// A queue waited on long after its last submission (docs/gpu.md, "A queue
// idle for 2 GiB of commands"). Venus turns a fence-only submission, which
// vkQueueWaitIdle is, into a wait for the ring position of the queue's
// last real one, a 32-bit count of bytes; once the ring had gone 2 to 4
// GiB further that position looked ahead of it, and virglrenderer took
// the wait for an impossible one and dropped the context: a lost device
// minutes into a game with a device it seldom uses.
//
// Submits a command buffer, sends 3 GiB of descriptor updates (which
// submit nothing), and waits for the queue. Prints "ringwrap ok".
#include <stdint.h>
#include <stdio.h>
#include <vulkan/vulkan.h>

#define CHECK(x)                                          \
    do {                                                  \
        VkResult r_ = (x);                                \
        if (r_ != VK_SUCCESS) {                           \
            printf("%s failed: %d\n", #x, r_);            \
            return 1;                                     \
        }                                                 \
    } while (0)

// Small enough to go in the ring itself (Venus puts a command over 8 KiB
// in memory of its own): 24 bytes for each buffer, and the rest more.
enum { COUNT = 300 };
#define BEHIND (3ull << 30)

int main(void) {
    VkApplicationInfo app = {.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_3};
    VkInstanceCreateInfo ici = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app};
    VkInstance inst;
    CHECK(vkCreateInstance(&ici, NULL, &inst));
    VkPhysicalDevice pd;
    uint32_t n = 1;
    vkEnumeratePhysicalDevices(inst, &n, &pd);
    if (!n) {
        printf("no device\n");
        return 1;
    }
    float prio = 1;
    VkDeviceQueueCreateInfo qi = {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueCount = 1, .pQueuePriorities = &prio};
    VkDeviceCreateInfo di = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1, .pQueueCreateInfos = &qi};
    VkDevice d;
    CHECK(vkCreateDevice(pd, &di, NULL, &d));
    VkQueue q;
    vkGetDeviceQueue(d, 0, 0, &q);

    VkBufferCreateInfo bi = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = 256, .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT};
    VkBuffer buf;
    CHECK(vkCreateBuffer(d, &bi, NULL, &buf));
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(d, buf, &req);
    VkMemoryAllocateInfo mi = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = req.size,
                               .memoryTypeIndex = (uint32_t)__builtin_ctz(req.memoryTypeBits)};
    VkDeviceMemory mem;
    CHECK(vkAllocateMemory(d, &mi, NULL, &mem));
    CHECK(vkBindBufferMemory(d, buf, mem, 0));

    VkDescriptorSetLayoutBinding b = {.descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .descriptorCount = COUNT, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT};
    VkDescriptorSetLayoutCreateInfo li = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, .bindingCount = 1, .pBindings = &b};
    VkDescriptorSetLayout layout;
    CHECK(vkCreateDescriptorSetLayout(d, &li, NULL, &layout));
    VkDescriptorPoolSize size = {VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, COUNT};
    VkDescriptorPoolCreateInfo dpi = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, .maxSets = 1, .poolSizeCount = 1, .pPoolSizes = &size};
    VkDescriptorPool dp;
    CHECK(vkCreateDescriptorPool(d, &dpi, NULL, &dp));
    VkDescriptorSetAllocateInfo dai = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO, .descriptorPool = dp, .descriptorSetCount = 1, .pSetLayouts = &layout};
    VkDescriptorSet set;
    CHECK(vkAllocateDescriptorSets(d, &dai, &set));

    // A real submission: Venus skips one with nothing in it.
    VkCommandPoolCreateInfo pi = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
    VkCommandPool pool;
    CHECK(vkCreateCommandPool(d, &pi, NULL, &pool));
    VkCommandBufferAllocateInfo cai = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = pool, .commandBufferCount = 1};
    VkCommandBuffer cb;
    CHECK(vkAllocateCommandBuffers(d, &cai, &cb));
    VkCommandBufferBeginInfo cbi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    CHECK(vkBeginCommandBuffer(cb, &cbi));
    CHECK(vkEndCommandBuffer(cb));
    VkSubmitInfo si = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &cb};
    CHECK(vkQueueSubmit(q, 1, &si, VK_NULL_HANDLE));
    CHECK(vkQueueWaitIdle(q));

    static VkDescriptorBufferInfo infos[COUNT];
    for (int i = 0; i < COUNT; i++)
        infos[i] = (VkDescriptorBufferInfo){buf, 0, VK_WHOLE_SIZE};
    VkWriteDescriptorSet w = {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = set, .descriptorCount = COUNT,
                              .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, .pBufferInfo = infos};
    for (uint64_t sent = 0; sent < BEHIND; sent += COUNT * sizeof infos[0])
        vkUpdateDescriptorSets(d, 1, &w, 0, NULL);
    CHECK(vkQueueWaitIdle(q));
    // And the device is still there.
    CHECK(vkQueueSubmit(q, 1, &si, VK_NULL_HANDLE));
    CHECK(vkQueueWaitIdle(q));
    printf("ringwrap ok\n");
    return 0;
}

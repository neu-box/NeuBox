#ifndef NEU_BOX_TELEMETRY_BRIDGE_H
#define NEU_BOX_TELEMETRY_BRIDGE_H

#include <stdint.h>
#include <stddef.h>

/* Official NVML ABI layouts (only the fields read by this collector). */
typedef struct {
    unsigned int pid;
    unsigned long long usedGpuMemory;
} nb_nvml_process_v1_t;

typedef struct {
    unsigned int pid;
    unsigned long long usedGpuMemory;
    unsigned int gpuInstanceId;
    unsigned int computeInstanceId;
} nb_nvml_process_t;

typedef struct {
    unsigned long long total;
    unsigned long long free;
    unsigned long long used;
} nb_nvml_memory_t;

typedef struct {
    unsigned int version;
    unsigned long long total;
    unsigned long long reserved;
    unsigned long long free;
    unsigned long long used;
} nb_nvml_memory_v2_t;

typedef struct {
    char busIdLegacy[16];
    unsigned int domain;
    unsigned int bus;
    unsigned int device;
    unsigned int pciDeviceId;
    unsigned int pciSubSystemId;
    char busId[32];
} nb_nvml_pci_info_t;

typedef struct {
    unsigned int gpu;
    unsigned int memory;
} nb_nvml_utilization_t;

/* Official DCMI ABI layouts documented by Ascend A2 HDK 26.1. */
typedef struct {
    unsigned int vendor_id;
    unsigned int sub_vendor_id;
    unsigned int device_id;
    unsigned int sub_device_id;
    int domain;
    unsigned int bus;
    unsigned int device;
    unsigned int function;
    unsigned char reserve[32];
} nb_dcmi_pcie_info_all_t;

typedef struct {
    uint64_t size;
    uint32_t freq;
    uint32_t _reserved_padding;
    uint64_t usage;
    int32_t temp;
    uint32_t bandwidth;
} nb_dcmi_hbm_info_t;

typedef struct {
    int proc_id;
    int _reserved_padding;
    unsigned long proc_mem_usage;
} nb_dcmi_proc_mem_info_t;

int nb_nvml_init(void *fn);
int nb_nvml_shutdown(void *fn);
const char *nb_nvml_error_string(void *fn, int code);
int nb_nvml_count(void *fn, unsigned int *count);
int nb_nvml_handle_by_index(void *fn, unsigned int index, void **device);
int nb_nvml_handle_by_pci(void *fn, const char *bdf, void **device);
int nb_nvml_pci_info(void *fn, void *device, nb_nvml_pci_info_t *info);
int nb_nvml_minor(void *fn, void *device, unsigned int *minor);
int nb_nvml_memory_v1(void *fn, void *device, nb_nvml_memory_t *memory);
int nb_nvml_memory_v2(void *fn, void *device, nb_nvml_memory_v2_t *memory);
int nb_nvml_utilization(void *fn, void *device, nb_nvml_utilization_t *util);
int nb_nvml_uuid(void *fn, void *device, char *buffer, unsigned int length);
int nb_nvml_compute_processes_v1(void *fn, void *device, unsigned int *count, nb_nvml_process_v1_t *infos);
int nb_nvml_compute_processes_v2(void *fn, void *device, unsigned int *count, nb_nvml_process_t *infos);

/* dlopen + immediate dlerror capture on the same OS thread (dlerror is TLS). */
void *nb_dlopen_capture(const char *path, int flags, char *error_buf, size_t error_len);

int nb_dcmi_init(void *fn);
int nb_dcmi_card_list(void *fn, int *card_num, int *cards, int capacity);
int nb_dcmi_device_id_in_card(void *fn, int card, int *device_id_max, int *mcu_id, int *cpu_id);
int nb_dcmi_pcie_info_v2(void *fn, int card, int device, nb_dcmi_pcie_info_all_t *info);
int nb_dcmi_hbm_info(void *fn, int card, int device, nb_dcmi_hbm_info_t *info);
int nb_dcmi_utilization_rate(void *fn, int card, int device, int kind, int *rate);
int nb_dcmi_resource_info(void *fn, int card, int chip, nb_dcmi_proc_mem_info_t *infos, int *count);
int nb_dcmi_logic_id(void *fn, int *logic_id, int card, int device);
int nb_dcmi_phyid_from_logicid(void *fn, unsigned int logic_id, unsigned int *phy_id);

#endif

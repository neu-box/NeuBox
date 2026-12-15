#include "bridge.h"

#include <stddef.h>
#include <dlfcn.h>
#include <stdio.h>
#include <string.h>

void *nb_dlopen_capture(const char *path, int flags, char *error_buf, size_t error_len) {
    if (error_buf && error_len > 0) {
        error_buf[0] = '\0';
    }
    /* Clear any stale TLS error, then capture dlopen's own error immediately. */
    (void)dlerror();
    void *handle = dlopen(path, flags);
    if (handle == NULL) {
        const char *message = dlerror();
        if (message == NULL || *message == '\0') {
            message = "dlopen failed";
        }
        if (error_buf && error_len > 0) {
            size_t limit = error_len - 1;
            if (limit > 511) {
                limit = 511;
            }
            size_t out = 0;
            while (message[out] != '\0' && out < limit) {
                unsigned char ch = (unsigned char)message[out];
                if (ch < 0x20 || ch == 0x7f) {
                    ch = ' ';
                }
                error_buf[out++] = (char)ch;
            }
            error_buf[out] = '\0';
        }
    }
    return handle;
}

int nb_nvml_init(void *fn) {
    typedef int (*f_t)(void);
    return ((f_t)fn)();
}

int nb_nvml_shutdown(void *fn) {
    typedef int (*f_t)(void);
    return ((f_t)fn)();
}

const char *nb_nvml_error_string(void *fn, int code) {
    typedef const char *(*f_t)(int);
    return ((f_t)fn)(code);
}

int nb_nvml_count(void *fn, unsigned int *count) {
    typedef int (*f_t)(unsigned int *);
    return ((f_t)fn)(count);
}

int nb_nvml_handle_by_index(void *fn, unsigned int index, void **device) {
    typedef int (*f_t)(unsigned int, void **);
    return ((f_t)fn)(index, device);
}

int nb_nvml_handle_by_pci(void *fn, const char *bdf, void **device) {
    typedef int (*f_t)(const char *, void **);
    return ((f_t)fn)(bdf, device);
}

int nb_nvml_pci_info(void *fn, void *device, nb_nvml_pci_info_t *info) {
    typedef int (*f_t)(void *, nb_nvml_pci_info_t *);
    return ((f_t)fn)(device, info);
}

int nb_nvml_minor(void *fn, void *device, unsigned int *minor) {
    typedef int (*f_t)(void *, unsigned int *);
    return ((f_t)fn)(device, minor);
}

int nb_nvml_memory_v1(void *fn, void *device, nb_nvml_memory_t *memory) {
    typedef int (*f_t)(void *, nb_nvml_memory_t *);
    return ((f_t)fn)(device, memory);
}

int nb_nvml_memory_v2(void *fn, void *device, nb_nvml_memory_v2_t *memory) {
    typedef int (*f_t)(void *, nb_nvml_memory_v2_t *);
    return ((f_t)fn)(device, memory);
}

int nb_nvml_utilization(void *fn, void *device, nb_nvml_utilization_t *util) {
    typedef int (*f_t)(void *, nb_nvml_utilization_t *);
    return ((f_t)fn)(device, util);
}

int nb_nvml_uuid(void *fn, void *device, char *buffer, unsigned int length) {
    typedef int (*f_t)(void *, char *, unsigned int);
    return ((f_t)fn)(device, buffer, length);
}

int nb_nvml_compute_processes_v1(void *fn, void *device, unsigned int *count, nb_nvml_process_v1_t *infos) {
    typedef int (*f_t)(void *, unsigned int *, nb_nvml_process_v1_t *);
    return ((f_t)fn)(device, count, infos);
}

int nb_nvml_compute_processes_v2(void *fn, void *device, unsigned int *count, nb_nvml_process_t *infos) {
    typedef int (*f_t)(void *, unsigned int *, nb_nvml_process_t *);
    return ((f_t)fn)(device, count, infos);
}

int nb_dcmi_init(void *fn) {
    typedef int (*f_t)(void);
    return ((f_t)fn)();
}


int nb_dcmi_card_list(void *fn, int *card_num, int *cards, int capacity) {
    typedef int (*f_t)(int *, int *, int);
    return ((f_t)fn)(card_num, cards, capacity);
}

int nb_dcmi_device_id_in_card(void *fn, int card, int *device_id_max, int *mcu_id, int *cpu_id) {
    typedef int (*f_t)(int, int *, int *, int *);
    return ((f_t)fn)(card, device_id_max, mcu_id, cpu_id);
}

int nb_dcmi_pcie_info_v2(void *fn, int card, int device, nb_dcmi_pcie_info_all_t *info) {
    typedef int (*f_t)(int, int, nb_dcmi_pcie_info_all_t *);
    return ((f_t)fn)(card, device, info);
}

int nb_dcmi_hbm_info(void *fn, int card, int device, nb_dcmi_hbm_info_t *info) {
    typedef int (*f_t)(int, int, nb_dcmi_hbm_info_t *);
    return ((f_t)fn)(card, device, info);
}


int nb_dcmi_utilization_rate(void *fn, int card, int device, int kind, int *rate) {
    typedef int (*f_t)(int, int, int, int *);
    return ((f_t)fn)(card, device, kind, rate);
}

int nb_dcmi_resource_info(void *fn, int card, int chip, nb_dcmi_proc_mem_info_t *infos, int *count) {
    typedef int (*f_t)(int, int, nb_dcmi_proc_mem_info_t *, int *);
    return ((f_t)fn)(card, chip, infos, count);
}

int nb_dcmi_logic_id(void *fn, int *logic_id, int card, int device) {
    typedef int (*f_t)(int *, int, int);
    return ((f_t)fn)(logic_id, card, device);
}

int nb_dcmi_phyid_from_logicid(void *fn, unsigned int logic_id, unsigned int *phy_id) {
    typedef int (*f_t)(unsigned int, unsigned int *);
    return ((f_t)fn)(logic_id, phy_id);
}

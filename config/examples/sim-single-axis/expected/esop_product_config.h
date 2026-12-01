#ifndef ESOP_PRODUCT_CONFIG_H
#define ESOP_PRODUCT_CONFIG_H

#include <stdint.h>

#define ESOP_SII_FMMU_CAPACITY 16u

#define ESOP_RUNTIME_SDO_REQUESTS 8u
#define ESOP_MAX_SDO_OBJECT_BYTES 1024u

typedef struct { const char *name; uint16_t position; uint16_t station_address; uint8_t domain_id; uint8_t kind; uint32_t vendor_id; uint32_t product_code; uint32_t revision; uint32_t serial; uint8_t has_serial; uint8_t dc_required; uint8_t dc_reference_clock; const char *dc_op_mode; uint8_t has_dc_op_mode; uint32_t dc_cycle_time0_ns; int32_t dc_shift_time0_ns; int32_t dc_shift_time1_ns; int16_t dc_sync1_cycle_factor; uint16_t dc_assign_activate; int16_t dc_sync0_cycle_factor; uint8_t has_dc_sync_timing; uint32_t dc_sync_cycle_time0_ns; uint32_t dc_sync_cycle_time1_ns; int32_t dc_sync_shift_time0_ns; uint16_t dc_sync_assign_activate; uint16_t mailbox_send_address; uint16_t mailbox_send_capacity; uint16_t mailbox_receive_address; uint16_t mailbox_receive_capacity; uint8_t mailbox_send_sync_manager; uint8_t mailbox_send_control_byte; uint8_t mailbox_receive_sync_manager; uint8_t mailbox_receive_control_byte; uint8_t has_mailbox_status_bit; uint16_t mailbox_status_bit_address; uint8_t mailbox_status_bit_mask; uint8_t mailbox_status_bit_active_high; uint8_t sii_sync_manager_count; uint16_t sii_enabled_sync_managers; uint8_t sii_fmmu_count; uint8_t sii_fmmu_usages[ESOP_SII_FMMU_CAPACITY]; uint8_t has_watchdog; uint8_t has_watchdog_divider; uint16_t watchdog_divider; uint8_t has_process_data_watchdog; uint16_t process_data_watchdog_intervals; uint8_t requesting_id_supported; uint8_t has_requesting_id; uint16_t requesting_id; uint8_t coe_complete_access_supported; uint8_t coe_complete_access_enabled; uint8_t coe_sdo_information_supported; uint8_t coe_sdo_information_enabled; uint32_t sdo_information_offset; uint32_t sdo_information_count; uint8_t mailbox_capability; uint8_t pdo_configuration; uint8_t pdo_upload_supported; } esop_slave_config_t;
typedef struct { uint16_t slave_position; uint16_t index; uint8_t subindex; uint16_t data_type; uint16_t bit_length; uint8_t required_access; } esop_sdo_information_expectation_t;
typedef struct { const char *name; uint8_t id; uint32_t logical_address; uint32_t image_offset; uint32_t image_bytes; uint32_t output_bytes; uint32_t input_bytes; uint32_t period_ticks; uint32_t phase_ticks; uint16_t expected_wkc; } esop_domain_config_t;
typedef struct { uint16_t slave_position; uint8_t present; uint8_t domain_id; uint32_t domain_bit_offset; uint32_t max_age_cycles; uint8_t fmmu_index; uint32_t logical_start; uint8_t logical_start_bit; uint8_t logical_end_bit; uint16_t physical_start; uint8_t physical_start_bit; uint8_t fmmu_type; uint8_t enable; } esop_mailbox_status_mapping_t;
typedef struct { uint8_t domain_id; uint16_t slave_position; uint16_t assignment_index; uint8_t sync_manager; uint16_t object_index; uint8_t subindex; uint8_t direction; uint32_t bit_offset; uint8_t bit_length; uint8_t is_signed; uint8_t fixed; } esop_pdo_config_t;
typedef struct { uint8_t domain_id; uint8_t command; uint8_t index; uint32_t logical_address; uint32_t image_offset; uint16_t payload_len; uint16_t expected_wkc; uint8_t input; } esop_datagram_config_t;
typedef struct { const char *name; uint32_t source_pdo_index; uint32_t target_pdo_index; uint32_t target_quality_pdo_index; uint8_t invalid_fill; } esop_slave_copy_config_t;
typedef struct { const char *name; uint8_t index; uint16_t slave_position; int8_t mode; double position_scale; double velocity_scale; double torque_scale; int32_t position_offset; double min_position; double max_position; double max_velocity; double max_torque; double max_position_step; } esop_axis_config_t;

#define ESOP_PRODUCT_NAME "ESOP single-axis simulator"
#define ESOP_CONFIG_SHA256 "0a3d769b9a233d8a8996fa2d8df64a73a0d676a2fabcb94ddd586f36cf4b1ce9"
#define ESOP_ROBOT_ID UINT64_C(0x000000000000e501)
#define ESOP_POLICY_VERSION UINT32_C(1)
#define ESOP_SLAVE_COUNT 1u
#define ESOP_DOMAIN_COUNT 1u
#define ESOP_PDO_COUNT 11u
#define ESOP_DATAGRAM_COUNT 2u
#define ESOP_SLAVE_COPY_COUNT 0u
#define ESOP_SDO_INFORMATION_COUNT 11u
#define ESOP_AXIS_COUNT 1u
#define ESOP_SLAVE_STORAGE_COUNT (ESOP_SLAVE_COUNT ? ESOP_SLAVE_COUNT : 1u)
#define ESOP_DOMAIN_STORAGE_COUNT (ESOP_DOMAIN_COUNT ? ESOP_DOMAIN_COUNT : 1u)
#define ESOP_PDO_STORAGE_COUNT (ESOP_PDO_COUNT ? ESOP_PDO_COUNT : 1u)
#define ESOP_DATAGRAM_STORAGE_COUNT (ESOP_DATAGRAM_COUNT ? ESOP_DATAGRAM_COUNT : 1u)
#define ESOP_SLAVE_COPY_STORAGE_COUNT (ESOP_SLAVE_COPY_COUNT ? ESOP_SLAVE_COPY_COUNT : 1u)
#define ESOP_SDO_INFORMATION_STORAGE_COUNT (ESOP_SDO_INFORMATION_COUNT ? ESOP_SDO_INFORMATION_COUNT : 1u)
#define ESOP_AXIS_STORAGE_COUNT (ESOP_AXIS_COUNT ? ESOP_AXIS_COUNT : 1u)

static const uint16_t esop_procbuf_abi_version = 7u;
static const uint32_t esop_procbuf_region_bytes = 3360u;
static const uint64_t esop_procbuf_layout_hash = UINT64_C(0x09a8ab13ca90c1ee);

static const esop_slave_config_t esop_slaves[ESOP_SLAVE_STORAGE_COUNT] = {
  {"drive_0", 0u, UINT16_C(0x1001), 0u, 1u, UINT32_C(0x0000e500), UINT32_C(0x00004020), UINT32_C(0x00000001), UINT32_C(0x00000001), 1u, 1u, 1u, "DcSync", 1u, UINT32_C(1000000), INT32_C(0), INT32_C(0), INT16_C(0), UINT16_C(0x0300), INT16_C(1), 1u, UINT32_C(1000000), UINT32_C(0), INT32_C(0), UINT16_C(0x0300), UINT16_C(0x1000), UINT16_C(64), UINT16_C(0x1100), UINT16_C(64), 0u, UINT8_C(0x26), 1u, UINT8_C(0x22), 1u, UINT16_C(0x080d), UINT8_C(0x08), 1u, 4u, UINT16_C(0x000f), 3u, {1u, 2u, 3u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u}, 1u, 1u, UINT16_C(2500), 1u, UINT16_C(100), 1u, 1u, UINT16_C(0x0041), 1u, 1u, 1u, 1u, 0u, 11u, 2u, 2u, 1u},
};

static const esop_sdo_information_expectation_t esop_sdo_information_expectations[ESOP_SDO_INFORMATION_STORAGE_COUNT] = {
  {0u, UINT16_C(0x603f), 0u, UINT16_C(0x0006), 16u, UINT8_C(0x09)},
  {0u, UINT16_C(0x6040), 0u, UINT16_C(0x0006), 16u, UINT8_C(0x06)},
  {0u, UINT16_C(0x6041), 0u, UINT16_C(0x0006), 16u, UINT8_C(0x09)},
  {0u, UINT16_C(0x6060), 0u, UINT16_C(0x0002), 8u, UINT8_C(0x06)},
  {0u, UINT16_C(0x6061), 0u, UINT16_C(0x0002), 8u, UINT8_C(0x09)},
  {0u, UINT16_C(0x6064), 0u, UINT16_C(0x0004), 32u, UINT8_C(0x09)},
  {0u, UINT16_C(0x606c), 0u, UINT16_C(0x0004), 32u, UINT8_C(0x09)},
  {0u, UINT16_C(0x6071), 0u, UINT16_C(0x0003), 16u, UINT8_C(0x06)},
  {0u, UINT16_C(0x6077), 0u, UINT16_C(0x0003), 16u, UINT8_C(0x09)},
  {0u, UINT16_C(0x607a), 0u, UINT16_C(0x0004), 32u, UINT8_C(0x06)},
  {0u, UINT16_C(0x60ff), 0u, UINT16_C(0x0004), 32u, UINT8_C(0x06)},
};

static const esop_mailbox_status_mapping_t esop_mailbox_status_mappings[ESOP_SLAVE_STORAGE_COUNT] = {
  {0u, 1u, 0u, 224u, 1u, 2u, UINT32_C(0x0000101c), 0u, 0u, UINT16_C(0x080d), 3u, 1u, 1u},
};

static const esop_domain_config_t esop_domains[ESOP_DOMAIN_STORAGE_COUNT] = {
  {"motion", 0u, UINT32_C(0x00001000), 0u, 29u, 13u, 16u, 1u, 0u, 2u},
};

static const esop_pdo_config_t esop_pdos[ESOP_PDO_STORAGE_COUNT] = {
  {0u, 0u, UINT16_C(0x1600), 2u, UINT16_C(0x6040), 0u, 0u, 0u, 16u, 0u, 0u},
  {0u, 0u, UINT16_C(0x1600), 2u, UINT16_C(0x6060), 0u, 0u, 16u, 8u, 1u, 0u},
  {0u, 0u, UINT16_C(0x1600), 2u, UINT16_C(0x607a), 0u, 0u, 24u, 32u, 1u, 0u},
  {0u, 0u, UINT16_C(0x1600), 2u, UINT16_C(0x60ff), 0u, 0u, 56u, 32u, 1u, 0u},
  {0u, 0u, UINT16_C(0x1600), 2u, UINT16_C(0x6071), 0u, 0u, 88u, 16u, 1u, 0u},
  {0u, 0u, UINT16_C(0x1a00), 3u, UINT16_C(0x6041), 0u, 1u, 104u, 16u, 0u, 0u},
  {0u, 0u, UINT16_C(0x1a00), 3u, UINT16_C(0x6061), 0u, 1u, 120u, 8u, 1u, 0u},
  {0u, 0u, UINT16_C(0x1a00), 3u, UINT16_C(0x603f), 0u, 1u, 128u, 16u, 0u, 0u},
  {0u, 0u, UINT16_C(0x1a00), 3u, UINT16_C(0x6064), 0u, 1u, 144u, 32u, 1u, 0u},
  {0u, 0u, UINT16_C(0x1a00), 3u, UINT16_C(0x606c), 0u, 1u, 176u, 32u, 1u, 0u},
  {0u, 0u, UINT16_C(0x1a00), 3u, UINT16_C(0x6077), 0u, 1u, 208u, 16u, 1u, 0u},
};

static const esop_datagram_config_t esop_datagrams[ESOP_DATAGRAM_STORAGE_COUNT] = {
  {0u, UINT8_C(0x0b), 0u, UINT32_C(0x00001000), 0u, 13u, 1u, 0u},
  {0u, UINT8_C(0x0a), 1u, UINT32_C(0x0000100d), 13u, 16u, 1u, 1u},
};

static const esop_slave_copy_config_t esop_slave_copies[ESOP_SLAVE_COPY_STORAGE_COUNT] = {
  {0},
};

static const esop_axis_config_t esop_axes[ESOP_AXIS_STORAGE_COUNT] = {
  {"joint_0", 0u, 0u, 8, 100000.00000000000000000, 1000.00000000000000000, 100.00000000000000000, 0, -3.14159265358979312, 3.14159265358979312, 10.00000000000000000, 100.00000000000000000, 0.02000000000000000},
};

#endif

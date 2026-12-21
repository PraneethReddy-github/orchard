/** Synthetic devices in the format `orchardd --simulate` reads. */
const known = (value) => ({ state: "known", value });
const missing = { state: "unsupported" };

export const phone = {
  udid: "00008150-000TEST00000A001",
  trust: "trusted",
  facts: {
    name: "Mara’s iPhone",
    product_type: "iPhone18,1",
    os_version: "26.2",
    serial: known("TESTSERIAL01"),
    battery: {
      percent: known(82),
      charging: known(true),
      health_percent: known(94),
      cycles: known(211),
    },
    capacity_bytes: known(256e9),
    free_bytes: known(71.4e9),
  },
};

export const tablet = {
  udid: "00008132-000TEST00000B002",
  trust: "trusted",
  facts: {
    name: "Studio iPad with a deliberately long name that has to be shortened somewhere",
    product_type: "iPad16,3",
    os_version: "26.1",
    serial: { state: "unavailable" },
    battery: {
      percent: known(0),
      charging: known(false),
      health_percent: missing,
      cycles: missing,
    },
    capacity_bytes: known(1e12),
    free_bytes: known(912e9),
  },
};

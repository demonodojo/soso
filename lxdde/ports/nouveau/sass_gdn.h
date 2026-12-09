/* SASS del kernel `gdn_paso` (recurrencia Gated DeltaNet del decode de Qwen3.5/3.6, estado en VRAM). Un
 * juego por arquitectura, aparte de sass_sets.h para no tocar los blobs ya validados de los demás kernels.
 * Lo generan tools/gpu-gdn/cubin.py (NVRTC) + scripts/l6-g4f-emit-sass.py. */
#ifndef SASS_GDN_H
#define SASS_GDN_H

#include "gsp_sass.h"

extern const struct gsp_sass_set gsp_sass_set_gdn_sm86;
extern const struct gsp_sass_set gsp_sass_set_gdn_sm120;

#define GSP_SASS_GDN_SETS { &gsp_sass_set_gdn_sm86, &gsp_sass_set_gdn_sm120, }
#define GSP_SASS_GDN_COUNT 2u

#endif

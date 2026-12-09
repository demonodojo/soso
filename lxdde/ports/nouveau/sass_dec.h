/* SASS de los kernels del decode nativo (dec_nativo.cu: normas, conv, puerta, atención…), un juego por
 * arquitectura. Lo generan tools/gpu-dec/cubin.py (NVRTC) + scripts/l6-g4f-emit-sass.py. */
#ifndef SASS_DEC_H
#define SASS_DEC_H

#include "gsp_sass.h"

extern const struct gsp_sass_set gsp_sass_set_dec_sm86;
extern const struct gsp_sass_set gsp_sass_set_dec_sm120;

#define GSP_SASS_DEC_SETS { &gsp_sass_set_dec_sm86, &gsp_sass_set_dec_sm120, }
#define GSP_SASS_DEC_COUNT 2u

#endif

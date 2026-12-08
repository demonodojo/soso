/* Generado por tools/gpu-iq/cubin.py — NO EDITAR.
 * SASS del kernel nativo `matvec_iq` (i-quants y Q5_K), aparte de sass_sets.h para no tocar
 * los blobs ya validados de los demás kernels. */
#ifndef SASS_IQ_H
#define SASS_IQ_H

#include "gsp_sass.h"

#define GSP_IQ_TAB_BYTES 15512u
extern const unsigned char gsp_iq_tab[GSP_IQ_TAB_BYTES];

extern const struct gsp_sass_set gsp_sass_set_iq_sm86;

#define GSP_SASS_IQ_SETS { &gsp_sass_set_iq_sm86, }
#define GSP_SASS_IQ_COUNT 1u

#endif

s/^\( *\)param->enable_adaptive_quantization = 0;/\1param->aq_mode = 0;   \/* SVT-AV1 4 renamed it *\//
s/svt_av1_enc_init_handle(&svt_enc->svt_handle, svt_enc, &svt_enc->enc_params)/svt_av1_enc_init_handle(\&svt_enc->svt_handle, \&svt_enc->enc_params)/

"""
File: modules/ai_backend/inpaint/zits_pp/vendor/generators.py

Purpose:
The ZITS++ Fourier texture restoration network (FTR): a LaMa-style FFC
generator with VAN blocks, steered by a gated structure encoder that reads the
edge / line priors and the masked position encoding (MPE).

Key declarations:
- `FTRModel` - `forward(batch)` -> the generated image (B, 3, H, W) in -1..1;
- `VANFFCResNetGenerator` - the image generator (`G`);
- `StructureEncoder` - the prior encoder (`GCs`).

Notes:
- Ported from stablecabal/gyre `gyre/pipeline/inpainting/zitspp/generators.py`
  (commit a824b122ac64c54710761e0211d8f25e4b60bdf8), itself from
  ewrfcas/ZITS-PlusPlus `networks/generators.py`; licensed under the Apache
  License, Version 2.0 (see `LICENSE` in `zits_pp/`).
- Modified:
  - subset to the configuration of the pinned 512 model (`zits_pp/config.py`):
    `myFFCResNetGenerator` (the `not_use_van` variant), the `GFBlock` middle
    and the gradient / `not_use_line` structure inputs are gone; a
    configuration asking for any of them, or for VAN blocks between the FFC
    blocks, is refused with `ValueError` (upstream silently built an EMPTY
    middle for `use_VAN_between_FFC: True`);
  - the configuration's `print` calls are gone (module logger at DEBUG);
  - `forward_with_prior` and `FTRModel.forward` unchanged apart from the
    dropped branches; `StructureEncoder` requires `rezero_for_mpe` (its
    `forward` always used the MPE embeddings);
  - file header, type hints and docstrings added.
  The computation, module and parameter names (checkpoint keys) are unchanged.
"""

from __future__ import annotations

import logging
from collections.abc import Callable, Mapping
from typing import Any

import torch
import torch.nn as nn

from .ffc import ResnetBlock_remove_IN
from .layers import GateConv, MaskedSinusoidalPositionalEmbedding, MultiLabelEmbedding, ResnetBlock
from .van import VANBlock

log = logging.getLogger(__name__)

# The FTR middle: nine FFC residual blocks (upstream literal).
_MIDDLE_BLOCKS = 9

_ACTIVATIONS: dict[str, Callable[..., nn.Module]] = {
    'relu': nn.ReLU,
    'swish': nn.SiLU,
}


def _activation(config: Mapping[str, Any]) -> Callable[..., nn.Module]:
    """The activation class named by `config['activation']`; anything else is a `ValueError`.

    Upstream silently used `nn.Identity` for an unknown name.
    """
    name = config['activation']
    act = _ACTIVATIONS.get(name)
    if act is None:
        raise ValueError(f"FTR: unsupported activation {name!r} (supported: {sorted(_ACTIVATIONS)})")
    log.debug("FTR activation: %s", name)
    return act


class VANFFCResNetGenerator(nn.Module):
    """The FTR image generator: conv encoder with VAN blocks, nine FFC residual blocks, VAN + deconv decoder.

    Raises `ValueError` for a configuration other than FFC middle blocks
    without VAN between them (`use_GFBlock` and `use_VAN_between_FFC` false).
    """

    def __init__(self, config: Mapping[str, Any]) -> None:
        super().__init__()
        if config['use_GFBlock'] is not False or config['use_VAN_between_FFC'] is not False:
            raise ValueError(
                "FTR: only the FFC middle without VAN between blocks is supported "
                f"(use_GFBlock={config['use_GFBlock']!r}, use_VAN_between_FFC={config['use_VAN_between_FFC']!r})"
            )
        act = _activation(config)

        self.enconv1 = nn.Sequential(*[nn.ReflectionPad2d(3),
                                       nn.Conv2d(in_channels=4, out_channels=64, kernel_size=7, padding=0),
                                       nn.BatchNorm2d(64), act(True)])
        self.enconv2 = nn.Sequential(*[nn.Conv2d(in_channels=64, out_channels=128, kernel_size=3, stride=2, padding=1),
                                       nn.BatchNorm2d(128), act(True),
                                       VANBlock(dim=128, kernel_size=config['van_kernel_size'],
                                                dilation=config['van_dilation'], act_layer=act)])
        self.enconv3 = nn.Sequential(*[nn.Conv2d(in_channels=128, out_channels=256, kernel_size=3, stride=2, padding=1),
                                       nn.BatchNorm2d(256), act(True),
                                       VANBlock(dim=256, kernel_size=config['van_kernel_size'],
                                                dilation=config['van_dilation'], act_layer=act)])
        self.enconv4 = nn.Sequential(*[nn.Conv2d(in_channels=256, out_channels=512, kernel_size=3, stride=2, padding=1),
                                       nn.BatchNorm2d(512), act(True),
                                       VANBlock(dim=512, kernel_size=config['van_kernel_size'],
                                                dilation=config['van_dilation'], act_layer=act)])

        self.middle = nn.Sequential(*[ResnetBlock_remove_IN(512, 1, activation_layer=act) for _ in range(_MIDDLE_BLOCKS)])

        self.deconv1 = nn.Sequential(*[VANBlock(dim=512, kernel_size=config['van_kernel_size'],
                                                dilation=config['van_dilation'], act_layer=act),
                                       nn.ConvTranspose2d(512, 256, kernel_size=3, stride=2, padding=1, output_padding=1),
                                       nn.BatchNorm2d(256), act(True)])
        self.deconv2 = nn.Sequential(*[VANBlock(dim=256, kernel_size=config['van_kernel_size'],
                                                dilation=config['van_dilation'], act_layer=act),
                                       nn.ConvTranspose2d(256, 128, kernel_size=3, stride=2, padding=1, output_padding=1),
                                       nn.BatchNorm2d(128), act(True)])
        self.deconv3 = nn.Sequential(*[VANBlock(dim=128, kernel_size=config['van_kernel_size'],
                                                dilation=config['van_dilation'], act_layer=act),
                                       nn.ConvTranspose2d(128, 64, kernel_size=3, stride=2, padding=1, output_padding=1),
                                       nn.BatchNorm2d(64), act(True)])
        self.deconv4 = nn.Sequential(*[nn.ReflectionPad2d(3), nn.Conv2d(in_channels=64, out_channels=3, kernel_size=7, padding=0)])

        self.act_last = nn.Tanh()

    def forward_with_prior(self, x: torch.Tensor, rel_pos_emb: torch.Tensor, direct_emb: torch.Tensor,
                           str_feats: list[torch.Tensor]) -> torch.Tensor:
        """Generate from the masked image + mask `x` (B, 4, H, W) with the structure features added per stage.

        H and W must be multiples of 8 (three stride-2 stages). Answers
        (B, 3, H, W) in -1..1.
        """
        x = self.enconv1[:2](x)
        inp = x.to(torch.float32) + rel_pos_emb + direct_emb
        x = self.enconv1[2:](inp)

        x = self.enconv2[:1](x + str_feats[0])
        x = self.enconv2[1:](x)

        x = self.enconv3[:1](x + str_feats[1])
        x = self.enconv3[1:](x)

        x = self.enconv4[:1](x + str_feats[2])
        x = self.enconv4[1:](x)

        x = self.middle(x + str_feats[3])

        x = self.deconv1(x)
        x = self.deconv2(x)
        x = self.deconv3(x)
        x = self.deconv4(x)
        return self.act_last(x)


class StructureEncoder(nn.Module):
    """Gated encoder of the structure priors; answers per-stage features and the two MPE embeddings.

    Raises `ValueError` when `config['rezero_for_mpe']` is not true.
    """

    def __init__(self, config: Mapping[str, Any]) -> None:
        super().__init__()
        if config['rezero_for_mpe'] is not True:
            raise ValueError(f"FTR: the structure encoder needs rezero_for_mpe=True, got {config['rezero_for_mpe']!r}")
        self.config = config
        self.pad1 = nn.ReflectionPad2d(3)
        self.conv1 = GateConv(in_channels=config['prior_ch'], out_channels=64, kernel_size=7, stride=1, padding=0)
        self.bn1 = nn.BatchNorm2d(64)
        self.act = nn.ReLU(True)

        self.conv2 = GateConv(in_channels=64, out_channels=128, kernel_size=4, stride=2, padding=1)
        self.bn2 = nn.BatchNorm2d(128)

        self.conv3 = nn.Conv2d(in_channels=128, out_channels=256, kernel_size=4, stride=2, padding=1)
        self.bn3 = nn.BatchNorm2d(256)

        self.conv4 = nn.Conv2d(in_channels=256, out_channels=512, kernel_size=4, stride=2, padding=1)
        self.bn4 = nn.BatchNorm2d(512)

        self.middle = nn.Sequential(*[ResnetBlock(input_dim=512, out_dim=None, dilation=2) for _ in range(3)])
        self.alpha1 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

        self.convt1 = GateConv(512, 256, kernel_size=4, stride=2, padding=1, transpose=True)
        self.bnt1 = nn.BatchNorm2d(256)
        self.alpha2 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

        self.convt2 = GateConv(256, 128, kernel_size=4, stride=2, padding=1, transpose=True)
        self.bnt2 = nn.BatchNorm2d(128)
        self.alpha3 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

        self.convt3 = GateConv(128, 64, kernel_size=4, stride=2, padding=1, transpose=True)
        self.bnt3 = nn.BatchNorm2d(64)
        self.alpha4 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

        self.rel_pos_emb = MaskedSinusoidalPositionalEmbedding(num_embeddings=self.config['rel_pos_num'],
                                                               embedding_dim=64)
        self.direct_emb = MultiLabelEmbedding(num_positions=4, embedding_dim=64)
        self.alpha5 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)
        self.alpha6 = nn.Parameter(torch.tensor(0, dtype=torch.float32), requires_grad=True)

    def forward(self, x: torch.Tensor, rel_pos: torch.Tensor,
                direct: torch.Tensor) -> tuple[list[torch.Tensor], torch.Tensor, torch.Tensor]:
        """Encode the priors `x` (B, prior_ch, H, W).

        `rel_pos` (B, H, W) long distance codes below `rel_pos_num`, `direct`
        (B, H, W, 4) direction flags. Answers the four stage features (finest
        first), the position embedding and the direction embedding, each
        (B, 64, H, W).
        """
        x = self.pad1(x)
        x = self.conv1(x)
        x = self.bn1(x.to(torch.float32))
        x = self.act(x)

        x = self.conv2(x)
        x = self.bn2(x.to(torch.float32))
        x = self.act(x)

        x = self.conv3(x)
        x = self.bn3(x.to(torch.float32))
        x = self.act(x)

        x = self.conv4(x)
        x = self.bn4(x.to(torch.float32))
        x = self.act(x)

        return_feats = []
        x = self.middle(x)
        return_feats.append(x * self.alpha1)

        x = self.convt1(x)
        x = self.bnt1(x.to(torch.float32))
        x = self.act(x)
        return_feats.append(x * self.alpha2)

        x = self.convt2(x)
        x = self.bnt2(x.to(torch.float32))
        x = self.act(x)
        return_feats.append(x * self.alpha3)

        x = self.convt3(x)
        x = self.bnt3(x.to(torch.float32))
        x = self.act(x)
        return_feats.append(x * self.alpha4)

        return_feats = return_feats[::-1]

        b, h, w = rel_pos.shape
        rel_pos = rel_pos.reshape(b, h * w)
        rel_pos_emb = self.rel_pos_emb(rel_pos).reshape(b, h, w, -1).permute(0, 3, 1, 2) * self.alpha5
        direct = direct.reshape(b, h * w, 4).to(torch.float32)
        direct_emb = self.direct_emb(direct).reshape(b, h, w, -1).permute(0, 3, 1, 2) * self.alpha6

        return return_feats, rel_pos_emb, direct_emb


class FTRModel(nn.Module):
    """The FTR (`g_class`): structure encoder `GCs` + VAN/FFC generator `G`.

    Raises `ValueError` for a configuration the pinned 512 model does not use
    (`use_gradient`, `not_use_van`, `not_use_line`).
    """

    def __init__(self, config: Mapping[str, Any]) -> None:
        super().__init__()
        if config['use_gradient'] is not False or config.get('not_use_van', False) or config.get('not_use_line', False):
            raise ValueError(
                "FTR: only the 512 model's configuration is supported "
                "(use_gradient=False, VAN generator, line prior on)"
            )
        if config['prior_ch'] != 3:
            raise ValueError(f"FTR: prior_ch must be 3 (edge, line, mask), got {config['prior_ch']!r}")
        self.config = config
        self.G = VANFFCResNetGenerator(config)
        self.GCs = StructureEncoder(config)

    def forward(self, batch: Mapping[str, torch.Tensor]) -> torch.Tensor:
        """Generate the image from `batch`.

        Keys: `image` (B, 3, H, W) in -1..1, `mask` (B, 1, H, W) with 1 =
        hole, `edge` and `line` (B, 1, H, W) in 0..1, `rel_pos` (B, H, W) long,
        `direct` (B, H, W, 4). Answers (B, 3, H, W) in -1..1 (the whole image,
        not composited).
        """
        img = batch['image']
        mask = batch['mask']
        masked_img = img * (1 - mask)

        masked_img = torch.cat([masked_img, mask], dim=1)
        masked_str = torch.cat([batch['edge'], batch['line'], mask], dim=1)

        str_feats, rel_pos_emb, direct_emb = self.GCs(masked_str, batch['rel_pos'], batch['direct'])
        return self.G.forward_with_prior(masked_img.to(torch.float32), rel_pos_emb, direct_emb, str_feats)

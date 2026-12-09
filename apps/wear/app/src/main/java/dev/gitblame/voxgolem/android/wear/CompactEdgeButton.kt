package dev.gitblame.voxgolem.android.wear

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.wear.compose.material3.IconButton
import androidx.wear.compose.material3.IconButtonDefaults
import androidx.wear.compose.material3.MaterialTheme

internal object CompactEdgeButtonDefaults {
    val Height = 48.dp
    val BottomInset = 6.dp
    val OccupiedHeight = Height + BottomInset
    val IconSize = 19.2.dp
    val ViewportExclusion = OccupiedHeight + 3.dp

    val ChatVisualSize = 32.dp
    val ChatVisualOffset = (Height - ChatVisualSize) / 2

    fun readingBottomInset(screenHeight: Dp): Dp = maxOf(screenHeight * 0.10f, BottomInset + ChatVisualSize + 3.dp)
}

/** Persistent action override: one native semantic target, clear of the round bezel and reader. */
@Composable
internal fun CompactEdgeButton(
    onClick: () -> Unit,
    enabled: Boolean = true,
    contentDescription: String,
    compactChatVisual: Boolean = false,
    content: @Composable () -> Unit,
) {
    // A scaffold EdgeButton collapses with scrolling. Use a full native 48dp target instead
    // of clipping its shape/semantics into the former 41.6dp resting height.
    val colors = MaterialTheme.colorScheme
    val buttonColors = if (compactChatVisual) IconButtonDefaults.iconButtonColors(
        containerColor = Color.Transparent,
        contentColor = colors.onPrimary,
        disabledContainerColor = Color.Transparent,
        disabledContentColor = colors.onSurface.copy(alpha = 0.38f),
    ) else IconButtonDefaults.filledIconButtonColors()
    IconButton(onClick = onClick, enabled = enabled,
        colors = buttonColors,
        modifier = Modifier.padding(bottom = CompactEdgeButtonDefaults.BottomInset)
            .size(CompactEdgeButtonDefaults.Height).semantics {
                this.contentDescription = contentDescription
            }) {
        val visual = if (compactChatVisual) Modifier.offset(y = CompactEdgeButtonDefaults.ChatVisualOffset)
            .size(CompactEdgeButtonDefaults.ChatVisualSize)
            .background(if (enabled) colors.primary else colors.onSurface.copy(alpha = 0.12f), CircleShape)
        else Modifier.size(CompactEdgeButtonDefaults.IconSize)
        Box(visual.clearAndSetSemantics { }, contentAlignment = Alignment.Center) { content() }
    }
}

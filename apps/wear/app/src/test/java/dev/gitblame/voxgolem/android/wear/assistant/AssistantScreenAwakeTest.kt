package dev.gitblame.voxgolem.android.wear.assistant

import android.os.Looper
import android.view.WindowManager
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class AssistantScreenAwakeTest {
    @Test fun chatUsesTheSystemDisplayTimeoutAfterResumeAndDraftUpdates() {
        val controller = Robolectric.buildActivity(SyntheticAssistantActivity::class.java).setup()
        val activity = controller.get()
        fun assertSystemTimeout() = assertEquals(0,
            activity.window.attributes.flags and WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        try {
            assertSystemTimeout()
            activity.synthetic.publish(activity.synthetic.state.copy(draft = "Synthetic draft"))
            Shadows.shadowOf(Looper.getMainLooper()).idle()
            assertSystemTimeout()
            controller.pause().resume()
            assertSystemTimeout()
        } finally { controller.pause().stop().destroy() }
    }
}

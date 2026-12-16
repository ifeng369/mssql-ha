import { createApp } from 'vue';
import { Button, DatePicker, Dialog, Drawer, Input, InputAdornment, InputNumber, Link, Loading, Popconfirm, Radio, RadioGroup, Select, Switch, Table, TabPanel, Tabs, Tag } from 'tdesign-vue-next';
import 'tdesign-vue-next/es/style/index.css';
import App from './App.vue';
import './styles/main.css';

const app = createApp(App);
[Button, DatePicker, Dialog, Drawer, Input, InputAdornment, InputNumber, Link, Loading, Popconfirm, Radio, RadioGroup, Select, Switch, Table, TabPanel, Tabs, Tag].forEach((c) => app.use(c));
app.mount('#app');
